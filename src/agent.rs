use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::time::sleep;
use tracing::{debug, info, warn};

use crate::api::MasterClient;
use crate::config::Config;
use crate::config::RuntimeKind;
use crate::docker::Docker;
use crate::error::{AgentError, Result};
use crate::file_tree::{FileTreeIndex, SYNC_BATCH};
use crate::files::Files;
use crate::migrations::Migrations;
use crate::model::{AckRequest, Command, NodeCapabilities, RealtimeConfig};
use crate::push;
use crate::rcon;
use crate::sftp::SftpService;
use crate::snapshot::Snapshotter;
use crate::state::StateStore;
use crate::telemetry::{has_player_mods, is_who_line, Artifact, Reporter};
use crate::tunnel::TunnelService;

/// Hur ofta servertelemetrin (inkl. loggrader) skickas. Regelgrinden och
/// chatt-triggers läser spelarens join-/chattrader därifrån, så kadensen är
/// också hur länge en inloggning kan stå oupptäckt.
const TELEMETRY_SECONDS: u64 = 10;

/// Tak för hur många köade kommandon ett varv får köra. En join köar en hel
/// grindkedja; taket hindrar en stor kö från att svälta telemetrin.
const MAX_COMMANDS_PER_TICK: usize = 10;

/// Hur ofta nya konsolrader läses och skickas (2026-11-25). Rapporten går
/// fortfarande var `TELEMETRY_SECONDS` och bär samma rader som reserv — den
/// här vägen är bara en snabbare leverans av join-/chattrader, inget nytt
/// sanningstillstånd.
const CONSOLE_PUSH_SECONDS: u64 = 1;

/// Hur länge agenten väntar innan den läser konsolraderna efter ett utfört
/// kommando (2026-11-26). Kommandot skrivs till serverns konsol-FIFO, men
/// svarsraden skrivs först när spelet hunnit läsa kommandot — utan en kort
/// paus läste posten raden före svaret och då hade den ändå fått vänta på
/// nästa sekundvarv.
const POST_COMMAND_PUSH_DELAY_MS: u64 = 150;

/// Tak för varvets periodiska svans: telemetrirapporten (en `docker logs`,
/// en stats- och en diskwalk per server), filindexets delta och SFTP-synken.
///
/// Svansen låg i samma serialiserade varv som konsolvägen, utan tak. Ett enda
/// långsamt steg — en `docker logs` som hinner nå sin 20 s-timeout, en
/// diskwalk över en stor värld eller en SFTPGo som inte svarar — höll då BÅDA
/// konsolvägarna gisslan: nya rader nådde panelen och köade kommandon nådde
/// servern först när hela varvet var klart (rapporterat som "upp mot 20
/// sekunder ibland", 2026-11-26). Budgeten är ett tak, inte en garanti: ett
/// steg som inte hinner klart loggas och görs om nästa varv.
const MAINTENANCE_BUDGET_SECONDS: u64 = 6;

/// En 404 på den snabba loggrutten stängde tidigare av vägen för resten av
/// processens livstid. En deploy kan svara 404 en kort stund, och då blev
/// noden kvar på 10 s-rapporten tills den startades om. Nu provas vägen igen
/// efter den här tiden.
const CONSOLE_PUSH_RETRY_SECONDS: u64 = 60;

/// Konsolraderna trycks ut före och efter svansen, men inte tätare än så här:
/// 1 s-varvet äger den vanliga kadensen.
const CONSOLE_PUSH_MIN_INTERVAL_MS: u64 = 900;

/// Etapp 1 av Rust-agenten: enrollment, heartbeat, claim och ack.
///
/// Kommandon som ännu inte är porterade ackas med `success=false` och
/// `RUNTIME_ERROR` så masterns kö inte fastnar på en lease som aldrig
/// besvaras. Det är avsiktligt synligt i panelen — ingen operation låtsas
/// lyckas.
pub struct Agent {
    cfg: Config,
    store: StateStore,
    api: MasterClient,
    docker: Docker,
    /// Servrar som körs som barnprocesser (native-läge, se
    /// docs/RUNTIME-NODE-PROCESS.md i mastern). Tom i containerläget.
    processes: crate::process::ProcessManager,
    /// JRE-installationen. Bara en process-nod använder den, men fältet finns
    /// alltid så `capabilities()` inte behöver grenas.
    java: crate::java::JavaRuntime,
    /// JRE-huvudversionerna som faktiskt fungerar på noden. Rapporteras vid
    /// anmälan, inte i hjärtat — mastern placerar efter det.
    java_majors: Vec<u32>,
    snapshot: Snapshotter,
    files: Files,
    file_tree: Arc<FileTreeIndex>,
    migrations: Migrations,
    /// Nodens egen SFTPGo. `None` när funktionen är avstängd med
    /// `CRAFTPILOT_SFTP_ENABLED=false`; agenten rapporterar då aldrig `sftp`.
    sftp: Option<SftpService>,
    /// Nodens tunnelklient (frpc). `None` när `CRAFTPILOT_TUNNEL=disabled`;
    /// agenten rapporterar då `tunnel-disabled` i stället för `tunnel`.
    tunnel: Option<TunnelService>,
    reporter: Reporter,
    last_report: Option<Instant>,
    assigned_servers: BTreeSet<String>,
    /// Servrar senaste rapporten såg som ONLINE — bara de kan få nya
    /// konsolrader, så den snabba vägen läser inte stoppade containrar.
    online_servers: BTreeSet<String>,
    /// Avstängd när mastern inte har den snabba loggrutten (äldre master).
    console_push: bool,
    /// När en avstängd snabb väg får provas igen
    /// (`CONSOLE_PUSH_RETRY_SECONDS`); `None` = aldrig avstängd.
    console_push_retry_at: Option<Instant>,
    /// Senaste konsolposten — svansen trycker bara ut rader som inte redan
    /// gått ut med 1 s-varvet.
    last_console_push: Option<Instant>,
    last_file_tree_progress: Option<String>,
    started_at: Instant,
    /// Push-signalen från nodens Reverb-kanal: väcker kommandoloopet så att
    /// ett nyköat kommando claimas direkt i stället för vid nästa poll.
    wake: Arc<tokio::sync::Notify>,
    /// Push-loopen. `None` tills mastern skickat en `realtime`-instruktion.
    push: Option<tokio::task::JoinHandle<()>>,
    push_url: Option<String>,
}

impl Agent {
    pub fn new(cfg: Config) -> Result<Self> {
        let mut store = StateStore::open(&cfg.state_dir)?;
        let api = MasterClient::new(cfg.master_url.clone())?;
        let sftp = if cfg.sftp.enabled {
            let password = ensure_sftp_admin_password(&mut store)?;
            Some(SftpService::new(&cfg, password)?)
        } else {
            None
        };
        let tunnel = if cfg.tunnel.enabled {
            Some(TunnelService::new(cfg.tunnel.clone()))
        } else {
            None
        };
        let docker = Docker::new(
            cfg.server_data_root.clone(),
            cfg.docker_data_root.clone().map(std::path::PathBuf::from),
            cfg.docker_network.clone(),
            cfg.allowed_images.clone(),
            cfg.stop_grace_seconds,
        );
        let snapshot = Snapshotter::new(
            cfg.server_data_root.clone(),
            cfg.master_url.clone(),
            cfg.data_gid,
        );
        let files = Files::new(
            cfg.server_data_root.clone(),
            cfg.max_edit_bytes,
            cfg.max_upload_bytes,
        );
        let file_tree = Arc::new(FileTreeIndex::new(
            cfg.server_data_root.clone(),
            cfg.state_dir.clone(),
        ));
        let migrations = Migrations::new(
            cfg.server_data_root.clone(),
            cfg.state_dir.clone(),
            cfg.data_gid,
        );
        let processes = crate::process::ProcessManager::new(
            cfg.state_dir.join("runtime").join("jre"),
            cfg.java_home.clone(),
            std::time::Duration::from_secs(cfg.stop_grace_seconds.max(1)),
        );
        let java = crate::java::JavaRuntime::new(
            cfg.state_dir.join("runtime").join("jre"),
            cfg.java_home.clone(),
        );
        Ok(Self {
            cfg,
            store,
            api,
            docker,
            processes,
            java,
            java_majors: Vec::new(),
            snapshot,
            files,
            file_tree,
            migrations,
            sftp,
            tunnel,
            reporter: Reporter::new(),
            last_report: None,
            assigned_servers: BTreeSet::new(),
            online_servers: BTreeSet::new(),
            console_push: true,
            console_push_retry_at: None,
            last_console_push: None,
            last_file_tree_progress: None,
            started_at: Instant::now(),
            wake: Arc::new(tokio::sync::Notify::new()),
            push: None,
            push_url: None,
        })
    }

    pub async fn run(mut self) -> Result<()> {
        self.remove_disabled_sftp().await;
        self.remove_disabled_tunnel()?;
        self.install_java().await;
        self.file_tree.start();
        self.start_session().await?;
        let result = self.main_loop().await;
        // Job Objectets kill-on-close täcker en kraschad agent; en vanlig
        // avstängning ska ändå städa innan processen avslutas.
        self.processes.shutdown().await;
        result
    }

    /// JRE:n måste finnas innan agenten anmäler sig. Mastern placerar bara en
    /// server på en nod som redan annonserar rätt Java, så en JRE som hämtas
    /// först vid START är en återvändsgränd: ingen `java_versions`, inget
    /// START-kommando. En misslyckad nedladdning stoppar inte agenten — den
    /// anmäler sig med de versioner som finns, och panelen säger att noden
    /// saknar Java i stället för att skapa en server som inte kan starta.
    async fn install_java(&mut self) {
        if self.cfg.runtime_kind != RuntimeKind::Process {
            return;
        }

        let majors = self.java.ensure(crate::java::INSTALL_BEFORE_ENROLL).await;
        info!(
            java_versions = ?majors,
            runtime = %self.java.runtime_root().display(),
            "java runtimes available"
        );
        self.java_majors = majors;
    }

    /// SFTP kan ha varit påslaget tidigare. Containern kör med restart-policy,
    /// så den måste tas bort när flaggan är av — annars fortsätter den servera
    /// filer på porten medan noden slutat rapportera \`sftp\`. Volymerna lämnas
    /// så värdnyckeln består.
    async fn remove_disabled_sftp(&self) {
        if self.cfg.sftp.enabled {
            return;
        }

        match crate::sftp::remove_disabled_container(&self.cfg.sftp.container_name).await {
            Ok(true) => info!("sftp is disabled: removed the leftover sftpgo container"),
            Ok(false) => {}
            Err(err) => warn!(error = %err, "could not remove the leftover sftpgo container"),
        }
    }

    /// Startar en session: säkerställ credential och en accepterad handshake.
    ///
    /// En sparad credential som mastern inte längre känner igen (noden är
    /// borttagen eller återskapad i panelen) får inte döda processen: då
    /// startar containern om i en evig loop med samma döda credential. Den
    /// släpps i stället och en ny enrollment fil:as, så agenten skriver ut en
    /// färsk claim-kod i loggen och väntar på att noden kopplas igen.
    async fn start_session(&mut self) -> Result<()> {
        loop {
            self.ensure_credentialed().await?;
            match self.handshake().await {
                Ok(()) => return Ok(()),
                Err(err) if needs_new_credential(&err) => {
                    warn!(
                        "the master rejected the saved node credential — filing a replacement enrollment request"
                    );
                    self.forget_credential()?;
                    // En registreringstoken som mastern nekar ska inte
                    // försökas igen i en tight loop: nästa varv går via
                    // själv-enrollment, som väntar på en ny claim.
                    if self.cfg.registration_token.is_some() {
                        self.cfg.registration_token = None;
                    }
                    sleep(Duration::from_secs(5)).await;
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Sparad credential vinner; annars engångstoken; annars själv-enrollment.
    async fn ensure_credentialed(&mut self) -> Result<()> {
        if let (Some(node_id), Some(credential)) = (
            self.store.state().node_id.clone(),
            self.store.state().credential.clone(),
        ) {
            self.api.set_credential(Some(credential));
            info!(node_id = %node_id, "using the saved node credential");
            // Desktop-panelen läser namnet ur loggen: det skrivs ut vid varje
            // start så en panel som startas om inte behöver vänta på nästa
            // claim för att visa vilken nod agenten är.
            if let Some(name) = self.store.state().node_name.clone() {
                info!(node_name = %name, "node name");
            }
            return Ok(());
        }

        if let (Some(node_id), Some(token)) = (
            self.cfg.node_id.clone(),
            self.cfg.registration_token.clone(),
        ) {
            let registered = self
                .api
                .register(&node_id, &token, self.cfg.runtime_kind, &self.java_majors)
                .await?;
            self.api.set_credential(Some(registered.credential.clone()));
            {
                let state = self.store.state_mut();
                state.node_id = Some(registered.node_id.clone());
                state.credential = Some(registered.credential);
                state.enrollment = None;
            }
            self.store.save()?;
            info!(node_id = %registered.node_id, "registered with the configured registration token");
            return Ok(());
        }

        self.self_enroll().await
    }

    /// Ett heartbeat direkt efter enrollment bevisar att credentialen
    /// fungerar innan första claim, och ger masterns intervall tillbaka.
    async fn handshake(&mut self) -> Result<()> {
        let node_id = self
            .store
            .state()
            .node_id
            .clone()
            .ok_or(AgentError::Unauthorized)?;
        let sequence = self.store.next_sequence()?;
        // Förmågorna rapporteras först när SFTPGo faktiskt svarar; före
        // första synken är listan tom, vilket också rensar ett gammalt
        // `sftp` från en tidigare process.
        let capabilities = NodeCapabilities::default();
        let heartbeat = self
            .api
            .heartbeat(&node_id, sequence, self.uptime_seconds(), &capabilities)
            .await?;
        info!(
            agent_version = %heartbeat.agent_version,
            heartbeat_interval_seconds = heartbeat.heartbeat_interval_seconds,
            server_data_root = %self.cfg.server_data_root.display(),
            "heartbeat accepted"
        );
        Ok(())
    }

    /// Skriver identity.conf och skriver ut koden så den syns i terminalen.
    async fn announce_claim_code(
        &mut self,
        claim_code: &str,
        request_id: &str,
        expires_at: &str,
    ) -> Result<()> {
        self.store
            .write_identity_file(claim_code, request_id, expires_at)?;
        info!(
            claim_code = %claim_code,
            claim_expires_at = %expires_at,
            identity_file = %self.store.identity_file_path().display(),
            "enter this claim code under My node in CraftPilot (also saved in identity.conf)"
        );
        Ok(())
    }

    /// Fil:ar en ny anmälan, sparar ärendet och skriver ut claim-koden.
    async fn create_enrollment(&mut self) -> Result<crate::state::Enrollment> {
        let created = self
            .api
            .create_enrollment(
                &self.cfg.hostname,
                &self.cfg.agent_version,
                self.cfg.reported_address.as_deref(),
                self.cfg.runtime_kind,
                &self.java_majors,
            )
            .await?;
        info!(
            request_id = %created.request_id,
            expires_at = %created.expires_at,
            "filed an enrollment request — link it under My node in CraftPilot"
        );
        if let Some(code) = created.claim_code.clone() {
            self.announce_claim_code(
                &code,
                &created.request_id,
                created.claim_expires_at.as_deref().unwrap_or(""),
            )
            .await?;
        }
        let enrollment = created.into_enrollment();
        {
            let state = self.store.state_mut();
            state.enrollment = Some(enrollment.clone());
            // Ett nytt ärende betyder att en tidigare avvisning inte längre
            // spärrar något; nästa avvisning sätter tiden på nytt.
            state.enrollment_rejected_at = None;
        }
        self.store.save()?;
        Ok(enrollment)
    }

    /// Hur länge kvar en avvisad anmälan spärrar nya ärenden.
    fn rejection_wait(&self) -> Option<Duration> {
        let rejected_at = self.store.state().enrollment_rejected_at?;
        let ready_at = rejected_at.saturating_add(self.cfg.enrollment_rejected_retry_seconds);
        let now = unix_seconds();
        (ready_at > now).then(|| Duration::from_secs(ready_at - now))
    }

    /// En avvisning är terminal för det ärendet: ärendet och den döda koden
    /// tas bort och tiden sparas, så varken nästa poll eller en omstart fil:ar
    /// ett nytt ärende.
    fn record_enrollment_rejection(&mut self) -> Result<()> {
        {
            let state = self.store.state_mut();
            state.enrollment = None;
            state.enrollment_rejected_at = Some(unix_seconds());
        }
        self.store.save()?;
        if let Err(err) = self.store.clear_identity_file() {
            warn!(error = %err, "could not remove the rejected identity.conf");
        }
        Ok(())
    }

    /// Förnyar claim-koden hos mastern och skriver ut den nya koden i
    /// terminalen och identity.conf. Mastern sparar den nya koden, så
    /// sysadminens inkorg visar samma kod som noden.
    async fn renew_claim_code(&mut self, enrollment: &crate::state::Enrollment) -> Result<()> {
        let refreshed = self
            .api
            .refresh_claim_code(&enrollment.request_id, &enrollment.request_secret)
            .await?;
        self.announce_claim_code(
            &refreshed.claim_code,
            &enrollment.request_id,
            refreshed.claim_expires_at.as_deref().unwrap_or(""),
        )
        .await
    }

    async fn self_enroll(&mut self) -> Result<()> {
        // En avvisad anmälan får inte bli en ny förfrågan varje poll: inkorgen
        // ska inte fyllas med dubbletter medan sysadminen redan sagt nej.
        while let Some(wait) = self.rejection_wait() {
            warn!(
                retry_in_seconds = wait.as_secs(),
                "the sysadmin rejected the enrollment request — waiting before filing another one"
            );
            sleep(wait).await;
        }

        let mut enrollment = match self.store.state().enrollment.clone() {
            Some(saved) => {
                // Ny start med ett sparat ärende: förnya koden så den som
                // ligger i terminalen/identity.conf alltid är giltig.
                match self.renew_claim_code(&saved).await {
                    Ok(()) => saved,
                    // Ärendet finns inte längre hos mastern: avvisat, utgånget
                    // eller redan förbrukat. Ett request-secret som mastern inte
                    // känner igen svarar 401, så det kan aldrig bli `invalid` i
                    // poll-svaret. Släpp ärendet och fil:a ett nytt, annars står
                    // agenten utan claim-kod för alltid.
                    Err(err) if needs_new_credential(&err) => {
                        warn!(
                            request_id = %saved.request_id,
                            "the saved enrollment request is gone — filing a new one"
                        );
                        self.create_enrollment().await?
                    }
                    // En sysadmin har avvisat ärendet. Det är inte samma sak
                    // som att mastern glömt det: fil:a inget nytt.
                    Err(AgentError::EnrollmentRejected) => {
                        warn!(
                            request_id = %saved.request_id,
                            "the sysadmin rejected the enrollment request — not filing another one"
                        );
                        self.record_enrollment_rejection()?;
                        return Err(AgentError::EnrollmentRejected);
                    }
                    Err(err) => {
                        warn!(
                            error = %err,
                            request_id = %saved.request_id,
                            "could not refresh the claim code; keeping the saved enrollment"
                        );
                        saved
                    }
                }
            }
            None => self.create_enrollment().await?,
        };
        // När den aktuella koden utfärdades. Masterns TTL är 30 min, så
        // koden förnyas en stund innan den går ut.
        let mut code_issued_at = Instant::now();

        loop {
            let poll = match self
                .api
                .poll_enrollment(&enrollment.request_id, &enrollment.request_secret)
                .await
            {
                Ok(poll) => poll,
                // Samma sak för poll: ett ärende mastern glömt bort (t.ex.
                // städat efter 24 h) svarar 401. Då ska agenten fil:a ett nytt
                // i stället för att dö med det gamla ärendet kvar på disk.
                Err(err) if needs_new_credential(&err) => {
                    warn!(
                        request_id = %enrollment.request_id,
                        "the enrollment request is unknown to the master — filing a new one"
                    );
                    enrollment = self.create_enrollment().await?;
                    code_issued_at = Instant::now();
                    continue;
                }
                Err(err) => return Err(err),
            };

            match poll.status.as_str() {
                "approved" => {
                    let (Some(node_id), Some(credential)) =
                        (poll.node_id.clone(), poll.credential.clone())
                    else {
                        warn!(
                            request_id = %enrollment.request_id,
                            "approved without a credential yet — polling again"
                        );
                        sleep(Duration::from_secs(5)).await;
                        continue;
                    };

                    self.api.set_credential(Some(credential.clone()));
                    {
                        let state = self.store.state_mut();
                        state.node_id = Some(node_id.clone());
                        state.credential = Some(credential);
                    }
                    self.store.save()?;

                    self.api
                        .complete_enrollment(&enrollment.request_id, &enrollment.request_secret)
                        .await?;
                    self.store.state_mut().enrollment = None;
                    self.store.save()?;
                    // Koden är förbrukad: ta bort den från disk.
                    if let Err(err) = self.store.clear_identity_file() {
                        warn!(error = %err, "could not remove the used identity.conf");
                    }

                    info!(node_id = %node_id, "enrollment completed");
                    return Ok(());
                }
                "pending" => {
                    // En anmälan kan ligga kvar i timmar. Koden går ut efter
                    // 30 min, så agenten förnyar den i tid — annars står
                    // ägaren utan giltig kod och måste starta om agenten.
                    if code_issued_at.elapsed()
                        >= Duration::from_secs(self.cfg.claim_code_refresh_seconds)
                    {
                        match self.renew_claim_code(&enrollment).await {
                            Ok(()) => code_issued_at = Instant::now(),
                            // En avvisning eller ett borta ärende hanteras som
                            // i starten: avvisning stänger, borta ärende fil:as
                            // på nytt.
                            Err(AgentError::EnrollmentRejected) => {
                                warn!(
                                    request_id = %enrollment.request_id,
                                    "the sysadmin rejected the enrollment request — not filing another one"
                                );
                                self.record_enrollment_rejection()?;
                                return Err(AgentError::EnrollmentRejected);
                            }
                            Err(err) if needs_new_credential(&err) => {
                                warn!(
                                    request_id = %enrollment.request_id,
                                    "the enrollment request is unknown to the master — filing a new one"
                                );
                                enrollment = self.create_enrollment().await?;
                                code_issued_at = Instant::now();
                            }
                            Err(err) => {
                                warn!(error = %err, "could not renew the claim code; trying again on the next poll");
                            }
                        }
                    }
                    sleep(Duration::from_secs(15)).await;
                }
                "rejected" => {
                    warn!(
                        request_id = %enrollment.request_id,
                        "the sysadmin rejected the enrollment request — not filing another one"
                    );
                    self.record_enrollment_rejection()?;
                    return Err(AgentError::EnrollmentRejected);
                }
                "expired" | "invalid" | "completed" => {
                    // Ett borta/gammalt ärende får aldrig retras för evigt
                    // (Python-buggen `master_request_failed status=401`): fil:a
                    // ett nytt ärende i stället.
                    warn!(
                        request_id = %enrollment.request_id,
                        status = %poll.status,
                        "the enrollment request is gone — filing a new one"
                    );
                    enrollment = self.create_enrollment().await?;
                    code_issued_at = Instant::now();
                }
                other => {
                    return Err(AgentError::Config(format!(
                        "unexpected enrollment status: {other}"
                    )))
                }
            }
        }
    }

    async fn main_loop(&mut self) -> Result<()> {
        let poll = Duration::from_secs(self.cfg.poll_seconds);
        // Egen klon: `select!` håller framtiden lånad medan armen kör, och
        // `tick` behöver `&mut self`.
        let wake = Arc::clone(&self.wake);
        // Absolut deadline i stället för en ny `sleep(poll)` per varv: den
        // snabba konsol-armen vaknar varje sekund, och en relativ sömn skulle
        // startas om hela tiden så att poll-varvet aldrig nådde fram.
        let mut next_tick = tokio::time::Instant::now() + poll;

        loop {
            tokio::select! {
                result = tokio::signal::ctrl_c() => {
                    result?;
                    info!("shutdown requested");
                    self.shutdown_tunnel().await;
                    return Ok(());
                }
                _ = tokio::time::sleep_until(next_tick) => {
                    self.tick_with_recovery().await;
                    next_tick = tokio::time::Instant::now() + poll;
                }
                _ = wake.notified() => {
                    // Ett kommando har köats på mastern: claima nu i stället
                    // för att vänta ut poll-intervallet. Pollningen finns
                    // kvar som garanti, så en tappad signal kostar bara en
                    // fördröjning — aldrig ett kommando.
                    debug!("wake received from the push channel");
                    self.tick_with_recovery().await;
                    next_tick = tokio::time::Instant::now() + poll;
                }
                _ = sleep(Duration::from_secs(CONSOLE_PUSH_SECONDS)) => {
                    // Nya konsolrader skickas sekunden de dyker upp: en join
                    // eller chattrad ska synas i panelen direkt i stället för
                    // vid nästa telemetrirapport.
                    self.push_console_lines().await;
                }
            }
        }
    }

    /// Nya konsolrader direkt till mastern (2026-11-25).
    ///
    /// Bara körande servrar läses: en stoppad container kan inte få nya rader,
    /// och `docker logs` per server och sekund ska inte kosta något i onödan.
    /// Cursorn flyttas först när mastern kvitterat, så en tappad post skickas
    /// om i stället för att tappas — rapportens 10 s-väg bär samma rader som
    /// reserv. En master utan rutten stänger av den här vägen helt.
    async fn push_console_lines(&mut self) {
        if !self.console_push {
            if !console_push_allowed(false, self.console_push_retry_at, Instant::now()) {
                return;
            }
            // Ett 404 mitt i en deploy är inte samma sak som en master utan
            // rutten: prova igen, och stäng av på nytt om svaret är 404.
            self.console_push = true;
            self.console_push_retry_at = None;
        }
        self.last_console_push = Some(Instant::now());
        let started = Instant::now();
        let Some(node_id) = self.store.state().node_id.clone() else {
            return;
        };

        let servers: Vec<String> = self
            .online_servers
            .intersection(&self.assigned_servers)
            .cloned()
            .collect();

        for id in servers {
            let since = self.store.log_cursor(&id).map(str::to_string);
            // En native server har ingen containerlogg: raderna kommer ur
            // processens egen ringbuffert, med sekvensen som cursor. Annars
            // går vägen via `docker logs` som förut. Spelarräkningen för en
            // process kommer från ping, inte från join/leave-rader här.
            let (logs, cursor) = match self
                .processes
                .new_lines(&id, log_sequence(since.as_deref()))
                .await
            {
                Some((logs, cursor)) => (logs, Some(cursor.to_string())),
                None => match self
                    .reporter
                    .new_logs(&self.docker, &id, since.as_deref())
                    .await
                {
                    Ok(batch) => batch,
                    Err(err) => {
                        debug!(server_id = %id, error = %err, "reading new console lines failed");
                        continue;
                    }
                },
            };
            if logs.is_empty() {
                continue;
            }

            let sequence = match self.store.next_sequence() {
                Ok(sequence) => sequence,
                Err(err) => {
                    warn!(error = %err, "advancing the console sequence failed");
                    return;
                }
            };
            let body = json!({
                "sequence": sequence,
                "lines": logs
                    .iter()
                    .map(|(ts, text)| json!({ "ts": ts, "text": text }))
                    .collect::<Vec<_>>(),
            });

            match self.api.report_console_lines(&node_id, &id, &body).await {
                Ok(_) => {
                    if let Some(cursor) = cursor.as_deref() {
                        if since.as_deref() != Some(cursor) {
                            if let Err(err) = self.store.set_log_cursor(&id, cursor) {
                                warn!(server_id = %id, error = %err, "saving the log cursor failed");
                            }
                        }
                    }
                }
                // En äldre master känner inte rutten: försök inte varje
                // sekund. Rapporten bär raderna som förut.
                Err(AgentError::Rejected { status: 404, .. }) => {
                    self.console_push = false;
                    self.console_push_retry_at = Some(Instant::now());
                    debug!(
                        "the master has no direct console endpoint; the report carries the lines"
                    );
                    return;
                }
                Err(err) => {
                    warn!(server_id = %id, error = %err, "posting console lines failed")
                }
            }
        }

        // En långsam post syns i loggen med sin tid: en hängd `docker logs`
        // eller ett mastersvar som dröjer är annars osynligt bakom nästa
        // till synes normala rad.
        let elapsed = started.elapsed();
        if elapsed >= Duration::from_secs(2) {
            warn!(
                elapsed_ms = elapsed.as_millis() as u64,
                "pushing console lines took long"
            );
        }
    }

    /// Konsolraderna före/efter ett långsamt steg i varvet. Utan det här låg
    /// 1 s-posten bakom hela svansen, så en chattrad kunde stå oupptäckt i
    /// tiotals sekunder på en nod med en stor värld.
    async fn push_console_lines_if_due(&mut self) {
        if self
            .last_console_push
            .is_some_and(|at| at.elapsed() < Duration::from_millis(CONSOLE_PUSH_MIN_INTERVAL_MS))
        {
            return;
        }

        self.push_console_lines().await;
    }

    /// Ett varv med samma återhämtning som förut: en avvisad credential
    /// leder till en ny anmälan, allt annat loggas och nästa varv försöker
    /// igen.
    async fn tick_with_recovery(&mut self) {
        let Err(err) = self.tick().await else {
            return;
        };

        if needs_new_credential(&err) {
            warn!("the master rejected the credential — filing a replacement enrollment request");
            if let Err(forget_err) = self.forget_credential() {
                warn!(error = %forget_err, "could not clear the rejected credential");
                return;
            }
            match self.self_enroll().await {
                Ok(()) => {}
                Err(AgentError::EnrollmentRejected) => warn!(
                    "the sysadmin rejected the replacement enrollment request; not filing another one"
                ),
                Err(enroll_err) => {
                    warn!(error = %enroll_err, "re-enrollment failed; retrying on the next poll");
                }
            }
        } else {
            warn!(error = %err, "poll failed");
        }
    }

    /// Sparar nodens namn när mastern rapporterar ett nytt. Loggar bara vid
    /// ändring, så loggen inte fylls av samma rad var femte sekund.
    fn remember_node_name(&mut self, name: &str) -> Result<()> {
        let name = name.trim();
        if name.is_empty() || self.store.state().node_name.as_deref() == Some(name) {
            return Ok(());
        }

        self.store.state_mut().node_name = Some(name.to_string());
        self.store.save()?;
        info!(node_name = %name, "node name");
        Ok(())
    }

    /// Agentprocessens drifttid. Skickas med heartbeat/claim så ägarvyn kan
    /// visa hur länge noden varit igång sedan senaste omstart.
    fn uptime_seconds(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }

    async fn tick(&mut self) -> Result<()> {
        let node_id = self
            .store
            .state()
            .node_id
            .clone()
            .ok_or(AgentError::Unauthorized)?;
        // Förmågorna från förra pollens SFTP- och tunnelsynk. En långsam
        // första image-pull får aldrig fördröja ett redan claimat kommando,
        // så själva synken körs efter kommandot i stället.
        let capabilities = self.capabilities();

        let sequence = self.store.next_sequence()?;
        let claim = self
            .api
            .claim(&node_id, sequence, self.uptime_seconds(), &capabilities)
            .await?;

        // Nodens namn kommer med varje claim (node_settings) — spara det när
        // det ändrats. Panelen godkänner namnbyten, så agenten får det nya
        // namnet i nästa svar utan att startas om.
        if let Some(settings) = claim.node_settings.as_ref() {
            self.remember_node_name(&settings.name)?;
        }

        // Push-instruktionen följer med varje claim, så en redan installerad
        // nod börjar använda Reverb utan nya miljövariabler (2026-11-25).
        if let Some(realtime) = claim.realtime.clone() {
            self.ensure_push(realtime, &node_id);
        }

        // Telemetrin hör inte till kommandokön: den måste skickas även när
        // claim är tomt, annars stannar panelens status så snart inget körs.
        //
        // 10 s i stället för 30 (2026-11-25): regelgrinden och chatt-triggers
        // läser join- och chattrader ur rapporten, så en inloggning kunde stå
        // oupptäckt i en halv minut innan prompten ens köades. Kadensen är
        // avvägd mot kostnaden: en `docker logs` och en stats-läsning per
        // server och varv.
        // Kommandot FÖRST (2026-11-26): claim-svaret är redan hämtat, och
        // telemetrin (docker logs, stats, filindex, SFTP-synk) får aldrig
        // ligga framför ett köat kommando. Förut kördes rapporten och
        // filsynken innan kommandot utfördes, så en konsolrad väntade på hela
        // varvets insamling innan den ens nådde servern.
        let mut any_urgent = false;
        // Ett utfört kommando har skrivit en svarsrad i konsolen som ska ut
        // direkt, inte vänta på nästa `CONSOLE_PUSH_SECONDS`-varv.
        let mut ran_commands = false;

        if let Some(mut command) = claim.command {
            // Flera kommandon per varv (2026-11-25): en enda join köar en hel
            // kedja (prompt, spelläge, interaktionslås, teleport, markör). Ett
            // kommando per poll gjorde att sista steget kom flera tiotal sekunder
            // efter prompten — spelaren hann gå iväg innan låset ens satts.
            // Kön claimas i ordning, så agenten tömmer den tills den är tom eller
            // taket nås; lease och ack är oförändrade.
            let mut executed = 0usize;

            loop {
                info!(
                    command_id = %command.id,
                    command_type = %command.command_type,
                    "claimed a command"
                );

                let ack = self.execute(&command).await;
                let result = self.api.acknowledge(&node_id, &command.id, &ack).await;
                any_urgent |= matches!(
                    command.command_type.as_str(),
                    "start" | "stop" | "cancel_start" | "delete_server" | "migration_stop"
                );

                match result {
                    Ok(_) => {}
                    Err(AgentError::Conflict(body)) => {
                        warn!(command_id = %command.id, error = %body, "lease expired before the acknowledge");
                    }
                    Err(err) => return Err(err),
                }

                executed += 1;
                ran_commands = true;
                if executed >= MAX_COMMANDS_PER_TICK {
                    break;
                }

                command = match self.claim_next(&node_id).await? {
                    Some(next) => next,
                    None => break,
                };
            }
        }

        // Svarsraden direkt till panelen (2026-11-26): förut väntade den på
        // nästa 1 s-varv, vilket var upp till en sekund av den uppmätta
        // konsol → panel-tiden (~1,5 s). Posten ligger före rapporten,
        // filindexet och SFTP-synken, och cursorn flyttas bara när mastern
        // kvitterat — en tappad post skickas om av nästa varv eller rapport.
        if ran_commands {
            tokio::time::sleep(Duration::from_millis(POST_COMMAND_PUSH_DELAY_MS)).await;
            self.push_console_lines().await;
        }

        let report_due = self
            .last_report
            .is_none_or(|at| at.elapsed() >= Duration::from_secs(TELEMETRY_SECONDS));
        // Nya konsolrader ut FÖRE svansen: en chattrad som kom under förra
        // varvet ska inte vänta på telemetrin.
        self.push_console_lines_if_due().await;

        // Ett livscykelkommando flyttar statusen, så panelen ska se den direkt
        // även när 10 s-fönstret inte gått ut.
        //
        // Hela svansen har en hård budget (2026-11-26). Den låg i samma
        // serialiserade varv som claim, utförande och konsolpost, utan tak: en
        // långsam `docker logs`, en diskwalk över en stor värld eller en
        // SFTPGo som inte svarar fördröjde då både rader till panelen och
        // kommandon till servern med upp till tiotals sekunder. Ett avbrutet
        // steg är ofarligt (rapporten, filsynken och SFTP-state görs om nästa
        // varv) och loggas, så en verkligt långsam nod syns i stället för att
        // bara kännas.
        let maintenance = async {
            if report_due || any_urgent {
                self.report_servers().await;
            }
            let assigned = self.assigned_servers.clone();
            self.file_tree.set_assigned(&assigned);
            self.sync_file_tree(&assigned).await;
            // SFTP-state synkas efter kommandot: nästa claim bär `sftp` och
            // värdnyckeln så snart SFTPGo svarar. Fel här stoppar aldrig
            // kommandoflödet — panelen slutar bara lova SFTP-slutpunkten.
            self.refresh_sftp().await;
            // Tunneläget hämtas efter SFTP:n: mastern äger portarna, och
            // klientens närvaro rapporteras redan innan hubben svarat `up`.
            self.refresh_tunnel().await;
        };
        match tokio::time::timeout(Duration::from_secs(MAINTENANCE_BUDGET_SECONDS), maintenance)
            .await
        {
            Ok(()) => {}
            Err(_) => warn!(
                budget_seconds = MAINTENANCE_BUDGET_SECONDS,
                "the maintenance round ran out of budget; the console paths keep their own cadence"
            ),
        }

        // Och en gång efter: rader som skrevs medan svansen körde.
        self.push_console_lines_if_due().await;

        Ok(())
    }

    /// Startar push-loopen första gången mastern säger var noden ska
    /// prenumerera. Samma URL startar den inte om; en ny URL (mastern har
    /// flyttats) ersätter den gamla. En misslyckad anslutning dödar aldrig
    /// agenten — loopen backar av och pollningen fortsätter oberoende.
    fn ensure_push(&mut self, cfg: RealtimeConfig, node_id: &str) {
        if self.push.is_some() && self.push_url.as_deref() == Some(cfg.url.as_str()) {
            return;
        }

        if let Some(handle) = self.push.take() {
            handle.abort();
        }

        self.push_url = Some(cfg.url.clone());
        self.push = Some(tokio::spawn(push::run(
            cfg,
            node_id.to_string(),
            self.api.clone(),
            Arc::clone(&self.wake),
        )));
    }

    /// Nästa kommando i kön, samma väg som huvudvarvet använder: samma
    /// sekvensräknare, samma lease och samma `node_settings`-hantering. Bara
    /// kommandot returneras — telemetrin ägs av varvet, inte av kön.
    async fn claim_next(&mut self, node_id: &str) -> Result<Option<Command>> {
        let capabilities = self.capabilities();
        let sequence = self.store.next_sequence()?;
        let claim = self
            .api
            .claim(node_id, sequence, self.uptime_seconds(), &capabilities)
            .await?;

        if let Some(settings) = claim.node_settings.as_ref() {
            self.remember_node_name(&settings.name)?;
        }

        Ok(claim.command)
    }

    /// STOP går först över RCON (Minecrafts eget `stop`), med `docker stop`
    /// som fallback. Migrationer använder samma väg så en källserver alltid
    /// stängs av städat innan datan arkiveras.
    async fn stop_server(&self, payload: &Value) -> Result<crate::docker::StopOutcome> {
        // En server som körs som barnprocess har ingen container och inget
        // RCON-fönster härifrån: stoppen går över processens stdin.
        if let Ok(server_id) = crate::docker::server_id(payload) {
            if self.processes.is_running(&server_id).await {
                let outcome = self.processes.stop(payload).await?;
                return Ok(crate::docker::StopOutcome {
                    already_stopped: outcome.already_stopped,
                });
            }
        }

        let settings = self.rcon_settings(payload);
        self.docker.stop(payload, settings.as_ref()).await
    }

    /// `cancel_start` avbryter en hängande STARTING. Mastern sätter CANCELLED
    /// först när acken bekräftar, så statusen speglar vad noden faktiskt gjorde.
    async fn cancel_start(&self, payload: &Value) -> Result<crate::docker::StopOutcome> {
        if let Ok(server_id) = crate::docker::server_id(payload) {
            if self.processes.is_running(&server_id).await {
                let outcome = self.processes.stop(payload).await?;
                return Ok(crate::docker::StopOutcome {
                    already_stopped: outcome.already_stopped,
                });
            }
        }

        self.docker.cancel_start(payload).await
    }

    /// Konsol: en process skriver till sin stdin, en container kör via
    /// `docker exec`. Samma svarsform, så acken ser likadan ut.
    async fn console_command(&self, payload: &Value) -> Result<String> {
        let running = match crate::docker::server_id(payload) {
            Ok(server_id) => self.processes.is_running(&server_id).await,
            Err(_) => false,
        };
        if running {
            self.processes.console(payload).await
        } else {
            self.docker.console(payload).await
        }
    }

    /// `delete_server` tar bort serverns runtime-spår på noden: containern
    /// först och datakatalogen sist, så en process som fortfarande skriver inte
    /// kan återskapa katalogen. Båda stegen är idempotenta — saknad container
    /// och saknad katalog är ett lyckat resultat.
    async fn delete_server(&mut self, payload: &Value) -> Result<()> {
        let server_id = crate::docker::server_id(payload)?;
        self.docker.remove_container(payload).await?;

        match deletable_server_data(&self.cfg.server_data_root, &server_id)? {
            Some(directory) => {
                std::fs::remove_dir_all(&directory).map_err(|err| {
                    AgentError::Runtime(format!("server data could not be removed: {err}"))
                })?;
                info!(server_id = %server_id, "server_data_deleted");
            }
            None => {
                info!(server_id = %server_id, "server_data_delete_noop reason=directory_missing");
            }
        }

        self.forget_rcon_password(&server_id);
        Ok(())
    }

    /// Lösenordet hör till serverns datakatalog: när den är borta ska inget
    /// gammalt lösenord ligga kvar i state-filen.
    fn forget_rcon_password(&mut self, server_id: &str) {
        if self
            .store
            .state_mut()
            .rcon_passwords
            .remove(server_id)
            .is_none()
        {
            return;
        }
        if let Err(err) = self.store.save() {
            warn!(server_id = %server_id, error = %err, "could not persist the removed rcon password");
        }
    }

    /// Lösenordet skapas en gång per Java-server och sparas i state-filen
    /// (0600). Ett state-fel får inte stoppa en start — då kör servern utan
    /// RCON och STOP använder SIGTERM som vanligt.
    fn ensure_rcon_password(&mut self, payload: &Value) -> Option<String> {
        let server_id = crate::docker::server_id(payload).ok()?;
        if !rcon::payload_is_java(payload) {
            return None;
        }
        if let Some(password) = self.store.state().rcon_passwords.get(&server_id) {
            return Some(password.clone());
        }

        let password = rcon::generate_password();
        self.store
            .state_mut()
            .rcon_passwords
            .insert(server_id.clone(), password.clone());
        if let Err(err) = self.store.save() {
            warn!(server_id = %server_id, error = %err, "could not persist the rcon password");
            return None;
        }
        info!(server_id = %server_id, "generated an rcon password");
        Some(password)
    }

    fn rcon_settings(&self, payload: &Value) -> Option<rcon::RconSettings> {
        let server_id = crate::docker::server_id(payload).ok()?;
        let password = self.store.state().rcon_passwords.get(&server_id)?.clone();
        let port =
            rcon::read_port(&self.cfg.server_data_root.join(&server_id)).unwrap_or(rcon::RCON_PORT);
        Some(rcon::RconSettings { port, password })
    }

    /// Kör START/STOP via Docker. Övriga operationer ackas ärligt som
    /// RUNTIME_ERROR så att masterns kö aldrig fastnar på en död lease.
    async fn execute(&mut self, command: &Command) -> AckRequest {
        let (success, result_code, message, container_id) = match command.command_type.as_str() {
            "start" => {
                // `process` i payloaden är masterns besked om att servern körs
                // nativt. Ett container-block får aldrig tolkas som en process.
                if command.payload.get("process").is_some() {
                    let outcome = self
                        .processes
                        .start(&command.payload, &self.cfg.server_data_root)
                        .await;
                    match outcome {
                        Ok(outcome) => (
                            true,
                            if outcome.already_running {
                                "ALREADY_RUNNING"
                            } else {
                                "STARTED"
                            }
                            .to_string(),
                            None,
                            None,
                        ),
                        Err(err) => {
                            warn!(command_id = %command.id, error = %err, "process start failed");
                            (
                                false,
                                "RUNTIME_ERROR".to_string(),
                                Some(ack_message(&err)),
                                None,
                            )
                        }
                    }
                } else {
                    let password = self.ensure_rcon_password(&command.payload);
                    match self
                        .docker
                        .start(&command.payload, password.as_deref())
                        .await
                    {
                        Ok(outcome) => (
                            true,
                            if outcome.already_running {
                                "ALREADY_RUNNING"
                            } else {
                                "STARTED"
                            }
                            .to_string(),
                            None,
                            Some(outcome.container_id),
                        ),
                        Err(err) => {
                            warn!(command_id = %command.id, error = %err, "start failed");
                            (
                                false,
                                "RUNTIME_ERROR".to_string(),
                                Some(ack_message(&err)),
                                None,
                            )
                        }
                    }
                }
            }
            "file_list" | "file_read" | "file_mutate" => {
                return self.file_command(command).await;
            }
            "file_download" => return self.download_command(command).await,
            "install_artifact" => return self.install_command(command).await,
            "migration_prepare"
            | "migration_export"
            | "migration_import"
            | "migration_commit"
            | "migration_delete_source" => {
                return self.migration_command(command).await;
            }
            "migration_stop" => match self.stop_server(&command.payload).await {
                Ok(_) => (true, "MIGRATION_STOPPED".to_string(), None, None),
                Err(err) => {
                    warn!(command_id = %command.id, error = %err, "migration stop failed");
                    (
                        false,
                        "RUNTIME_ERROR".to_string(),
                        Some(ack_message(&err)),
                        None,
                    )
                }
            },
            "console" => match self.console_command(&command.payload).await {
                Ok(raw) => (
                    true,
                    "CONSOLE_EXECUTED".to_string(),
                    Some(sha256_hex(&raw)),
                    None,
                ),
                Err(err) => {
                    warn!(command_id = %command.id, error = %err, "console failed");
                    (
                        false,
                        "RUNTIME_ERROR".to_string(),
                        Some(ack_message(&err)),
                        None,
                    )
                }
            },
            "snapshot" => {
                let node_id = self.store.state().node_id.clone();
                match node_id {
                    Some(node_id) => {
                        match self.snapshot.stage(&node_id, command, &self.api).await {
                            Ok(outcome) => (
                                true,
                                "SNAPSHOT_STAGED".to_string(),
                                Some(outcome.sha256),
                                Some(outcome.bytes.to_string()),
                            ),
                            Err(err) => {
                                warn!(command_id = %command.id, error = %err, "snapshot failed");
                                (
                                    false,
                                    "RUNTIME_ERROR".to_string(),
                                    Some(ack_message(&err)),
                                    None,
                                )
                            }
                        }
                    }
                    None => (
                        false,
                        "RUNTIME_ERROR".to_string(),
                        Some("the agent has no node id".to_string()),
                        None,
                    ),
                }
            }
            "stop" => match self.stop_server(&command.payload).await {
                Ok(outcome) => (
                    true,
                    if outcome.already_stopped {
                        "ALREADY_STOPPED"
                    } else {
                        "STOPPED"
                    }
                    .to_string(),
                    None,
                    None,
                ),
                Err(err) => {
                    warn!(command_id = %command.id, error = %err, "stop failed");
                    (
                        false,
                        "RUNTIME_ERROR".to_string(),
                        Some(ack_message(&err)),
                        None,
                    )
                }
            },
            "cancel_start" => match self.cancel_start(&command.payload).await {
                Ok(outcome) => (
                    true,
                    if outcome.already_stopped {
                        "ALREADY_STOPPED"
                    } else {
                        "START_CANCELLED"
                    }
                    .to_string(),
                    None,
                    None,
                ),
                Err(err) => {
                    warn!(command_id = %command.id, error = %err, "cancel start failed");
                    (
                        false,
                        "RUNTIME_ERROR".to_string(),
                        Some(ack_message(&err)),
                        None,
                    )
                }
            },
            "delete_server" => match self.delete_server(&command.payload).await {
                Ok(()) => (true, "SERVER_DELETED".to_string(), None, None),
                Err(err) => {
                    warn!(command_id = %command.id, error = %err, "delete server failed");
                    (
                        false,
                        "RUNTIME_ERROR".to_string(),
                        Some(ack_message(&err)),
                        None,
                    )
                }
            },
            other => {
                warn!(command_id = %command.id, command_type = other, "command is not implemented");
                (
                    false,
                    "RUNTIME_ERROR".to_string(),
                    Some(format!("{other} is not implemented in the Rust agent yet")),
                    None,
                )
            }
        };

        AckRequest {
            lease_token: command.lease_token.clone(),
            success,
            result_code,
            message,
            container_id,
        }
    }

    /// Artefaktinstallation (docs/RUNTIME-NODE-ARTIFACT-INSTALL.md): mastern
    /// har redan verifierat filen; agenten hämtar den med sin lease, verifierar
    /// storlek + SHA-256 och placerar den atomiskt i serverroten.
    ///
    /// Resultatkoden säger vad som hände. Panelens "installerad" kommer från
    /// nästa serverreport (`artifact_present`), aldrig från den här acken.
    async fn install_command(&self, command: &Command) -> AckRequest {
        let Some(node_id) = self.store.state().node_id.clone() else {
            return failure(command, "the agent has no node id");
        };
        let server_id = match crate::docker::server_id(&command.payload) {
            Ok(server_id) => server_id,
            Err(err) => {
                return AckRequest {
                    lease_token: command.lease_token.clone(),
                    success: false,
                    result_code: "ARTIFACT_INVALID".to_string(),
                    message: Some(ack_message(&err)),
                    container_id: None,
                }
            }
        };

        // Skriv aldrig i en serverrot vars container kör: filen skulle bytas
        // under drift och nästa start hade laddat en annan binär.
        let running = match self.docker.is_running(&server_id).await {
            Ok(running) => running,
            Err(err) => return failure(command, &ack_message(&err)),
        };

        let outcome = self
            .files
            .install_artifact(
                &command.payload,
                &self.api,
                &node_id,
                &command.id,
                &command.lease_token,
                running,
            )
            .await;

        AckRequest {
            lease_token: command.lease_token.clone(),
            success: outcome.result_code == "ARTIFACT_INSTALLED",
            result_code: outcome.result_code.to_string(),
            message: Some(outcome.message),
            container_id: None,
        }
    }

    /// Filoperationer levererar sitt `result_data` till mastern FÖRE acken
    /// — masterns ack verifierar att resultatet finns och matchar
    /// kommandots payload.
    async fn file_command(&self, command: &Command) -> AckRequest {
        let Some(node_id) = self.store.state().node_id.clone() else {
            return failure(command, "the agent has no node id");
        };

        let (result, result_code) = match command.command_type.as_str() {
            "file_list" => (self.files.list(&command.payload), "FILE_LISTED"),
            "file_read" => (self.files.read(&command.payload), "FILE_READ"),
            _ => (
                self.files
                    .mutate(
                        &command.payload,
                        &self.api,
                        &node_id,
                        &command.id,
                        &command.lease_token,
                    )
                    .await,
                "FILE_MUTATED",
            ),
        };

        let value = match result {
            Ok(value) => value,
            Err(err) => {
                warn!(command_id = %command.id, error = %err, "file operation failed");
                return failure(command, &ack_message(&err));
            }
        };

        if let Err(err) = self
            .api
            .store_result(&node_id, &command.id, &command.lease_token, &value)
            .await
        {
            warn!(command_id = %command.id, error = %err, "storing the file result failed");
            return failure(command, &ack_message(&err));
        }

        if command.command_type == "file_mutate" {
            if let Some(server_id) = command.server_id() {
                self.file_tree
                    .invalidate_after_mutation(server_id, &command.payload);
            }
        }

        AckRequest {
            lease_token: command.lease_token.clone(),
            success: true,
            result_code: result_code.to_string(),
            message: None,
            container_id: None,
        }
    }

    /// Filnedladdning: mastern får råbytes via PUT innan acken, och acken
    /// måste bära samma sha256 (message) och storlek (container_id) som
    /// mastern sparade.
    async fn download_command(&self, command: &Command) -> AckRequest {
        let Some(node_id) = self.store.state().node_id.clone() else {
            return failure(command, "the agent has no node id");
        };

        let (path, bytes) = match self.files.download_source(&command.payload) {
            Ok(source) => source,
            Err(err) => {
                warn!(command_id = %command.id, error = %err, "download source is invalid");
                return failure(command, &ack_message(&err));
            }
        };
        let digest = match tokio::task::spawn_blocking({
            let path = path.clone();
            move || sha256_file(&path)
        })
        .await
        {
            Ok(Ok(digest)) => digest,
            Ok(Err(err)) => {
                warn!(command_id = %command.id, error = %err, "hashing the download failed");
                return failure(command, "the file could not be read");
            }
            Err(_) => return failure(command, "hashing the download failed"),
        };

        let stored = match self
            .api
            .upload_file_result(&node_id, &command.id, &command.lease_token, &path, bytes)
            .await
        {
            Ok(stored) => stored,
            Err(err) => {
                warn!(command_id = %command.id, error = %err, "uploading the download failed");
                return failure(command, &ack_message(&err));
            }
        };
        let stored_sha = stored.get("sha256").and_then(Value::as_str);
        let stored_bytes = stored.get("bytes").and_then(Value::as_u64);
        if stored_sha != Some(digest.as_str()) || stored_bytes != Some(bytes) {
            warn!(command_id = %command.id, "the master stored a different file than was sent");
            return failure(command, "the master stored a different file than was sent");
        }

        AckRequest {
            lease_token: command.lease_token.clone(),
            success: true,
            result_code: "FILE_DOWNLOADED".to_string(),
            message: Some(digest),
            container_id: Some(bytes.to_string()),
        }
    }

    /// Migrationer: destinationen skapar nycklar och importerar, källan
    /// exporterar och raderar först efter masterns uttryckliga tillstånd.
    async fn migration_command(&self, command: &Command) -> AckRequest {
        let Some(node_id) = self.store.state().node_id.clone() else {
            return failure(command, "the agent has no node id");
        };

        let outcome = match command.command_type.as_str() {
            "migration_prepare" => self
                .migrations
                .prepare(&command.payload, &node_id)
                .map(|key| ("MIGRATION_PREPARED", Some(key), None)),
            "migration_export" => self
                .migrations
                .export(&command.payload, &node_id, &self.docker, &self.api, command)
                .await
                .map(|done| {
                    (
                        "MIGRATION_EXPORTED",
                        Some(done.sha256),
                        Some(done.bytes.to_string()),
                    )
                }),
            "migration_import" => self
                .migrations
                .import(&command.payload, &node_id, &self.api, command)
                .await
                .map(|done| {
                    (
                        "MIGRATION_STAGED",
                        Some(done.sha256),
                        Some(done.bytes.to_string()),
                    )
                }),
            "migration_commit" => self
                .migrations
                .commit(&command.payload, &node_id)
                .map(|_| ("MIGRATION_COMMITTED", None, None)),
            _ => self
                .migrations
                .delete_source(&command.payload, &node_id)
                .map(|_| ("MIGRATION_SOURCE_DELETED", None, None)),
        };

        match outcome {
            Ok((result_code, message, container_id)) => AckRequest {
                lease_token: command.lease_token.clone(),
                success: true,
                result_code: result_code.to_string(),
                message,
                container_id,
            },
            Err(err) => {
                warn!(command_id = %command.id, error = %err, "migration command failed");
                failure(command, &ack_message(&err))
            }
        }
    }

    /// Håller masterns filcache uppdaterad. En full återscanning sker vid
    /// start, när tilldelningen ändras och sedan var 30:e sekund; egna
    /// mutationer invaliderar bara den berörda katalogen.
    async fn sync_file_tree(&mut self, assigned: &BTreeSet<String>) {
        let Some(node_id) = self.store.state().node_id.clone() else {
            return;
        };
        let index = Arc::clone(&self.file_tree);
        let stage = index.progress();
        if self.last_file_tree_progress.as_deref() != Some(stage.as_str()) {
            match self.api.report_file_tree_progress(&node_id, &stage).await {
                Ok(_) => self.last_file_tree_progress = Some(stage),
                Err(err) => warn!(error = %err, "reporting file tree progress failed"),
            }
        }

        loop {
            let pending = index.pending_updates(assigned, SYNC_BATCH);
            if pending.is_empty() {
                break;
            }
            let directories = pending
                .iter()
                .map(|update| update.payload.clone())
                .collect::<Vec<_>>();
            let payload = json!({ "directories": directories });
            match self.api.sync_file_tree(&node_id, &payload).await {
                Ok(_) => index.acknowledge(&pending),
                Err(err) => {
                    warn!(error = %err, "syncing the file tree failed; keeping the delta for retry");
                    break;
                }
            }
        }
    }

    /// Rapporterar status, containerdata, spelare och nya konsolrader för
    /// varje server som mastern tilldelat noden. Varje rapport konsumerar
    /// ett nytt sekvensnummer (samma räknare som heartbeat/claim), annars
    /// avvisar mastern den som replay.
    async fn report_servers(&mut self) -> BTreeSet<String> {
        let Some(node_id) = self.store.state().node_id.clone() else {
            return self.assigned_servers.clone();
        };
        let listing = match self.api.servers(&node_id).await {
            Ok(listing) => listing,
            Err(err) => {
                warn!(error = %err, "fetching the assigned servers failed");
                return self.assigned_servers.clone();
            }
        };
        let Some(servers) = listing.get("servers").and_then(Value::as_array) else {
            return self.assigned_servers.clone();
        };
        let assigned = servers
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect::<BTreeSet<_>>();
        self.assigned_servers = assigned.clone();
        let artifacts = listing.get("artifacts");
        let mut online = BTreeSet::new();

        for id in servers.iter().filter_map(Value::as_str) {
            let artifact = artifacts.and_then(|map| map.get(id)).and_then(|entry| {
                Some(Artifact {
                    jar: entry.get("jar").and_then(Value::as_str)?,
                    min_bytes: entry.get("min_bytes").and_then(Value::as_u64).unwrap_or(0),
                })
            });
            let since = self.store.log_cursor(id).map(str::to_string);
            // En native server mäts ur sin egen process; containervägen svarar
            // `None` och äger då rapporten precis som förut.
            let sample = if let Some(process) = self
                .processes
                .sample(id, log_sequence(since.as_deref()))
                .await
            {
                let players = if process.status == "ONLINE" {
                    crate::ping::players_online("127.0.0.1", process.port).await
                } else {
                    None
                };
                let server_root = self.cfg.server_data_root.join(id);
                let artifact_present = artifact.map(|artifact| {
                    std::fs::metadata(server_root.join(artifact.jar))
                        .map(|meta| meta.len() >= artifact.min_bytes)
                        .unwrap_or(false)
                });
                // Samma fält som containervägen (2026-12-11): noden äger
                // filerna och konsolen även när servern körs som process.
                let has_mods = has_player_mods(&server_root);
                let who_lines = if process.status == "ONLINE" {
                    process
                        .logs
                        .iter()
                        .map(|(_, text)| text)
                        .filter(|text| is_who_line(text))
                        .take(64)
                        .cloned()
                        .collect()
                } else {
                    Vec::new()
                };
                crate::telemetry::Sample {
                    status: process.status,
                    cpu_percent: process.cpu_percent,
                    memory_used_mb: process.memory_used_mb,
                    memory_limit_mb: process.memory_limit_mb,
                    uptime_seconds: process.uptime_seconds,
                    players_online: players,
                    players_max: None,
                    disk_used_mb: None,
                    network_rx_bytes: None,
                    network_tx_bytes: None,
                    artifact_present,
                    has_mods,
                    who_lines,
                    logs: process.logs,
                    cursor: Some(process.cursor.to_string()),
                }
            } else {
                match self
                    .reporter
                    .sample(
                        &self.docker,
                        &self.cfg.server_data_root,
                        id,
                        since.as_deref(),
                        artifact,
                    )
                    .await
                {
                    Ok(sample) => sample,
                    Err(err) => {
                        warn!(server_id = %id, error = %err, "sampling server telemetry failed");
                        continue;
                    }
                }
            };
            if let Some(cursor) = sample.cursor.as_deref() {
                if since.as_deref() != Some(cursor) {
                    if let Err(err) = self.store.set_log_cursor(id, cursor) {
                        warn!(server_id = %id, error = %err, "saving the log cursor failed");
                    }
                }
            }

            if sample.status == "ONLINE" {
                online.insert(id.to_string());
            }

            let sequence = match self.store.next_sequence() {
                Ok(sequence) => sequence,
                Err(err) => {
                    warn!(error = %err, "advancing the report sequence failed");
                    return assigned;
                }
            };

            let mut report = serde_json::Map::new();
            report.insert("sequence".into(), json!(sequence));
            report.insert("server_id".into(), json!(id));
            report.insert("status".into(), json!(sample.status));
            if let Some(value) = sample.cpu_percent {
                report.insert("cpu_percent".into(), json!(value));
            }
            if let Some(value) = sample.memory_used_mb {
                report.insert("memory_used_mb".into(), json!(value));
            }
            if let Some(value) = sample.memory_limit_mb {
                report.insert("memory_limit_mb".into(), json!(value));
            }
            if let Some(value) = sample.uptime_seconds {
                report.insert("uptime_seconds".into(), json!(value));
            }
            if let Some(value) = sample.players_online {
                report.insert("players_online".into(), json!(value));
            }
            if let Some(value) = sample.players_max {
                report.insert("players_max".into(), json!(value));
            }
            if let Some(value) = sample.disk_used_mb {
                report.insert("disk_used_mb".into(), json!(value));
            }
            if let Some(value) = sample.artifact_present {
                report.insert("artifact_present".into(), json!(value));
            }
            // MODS-etiketten i panelen (2026-12-11): mastern kan inte läsa
            // nodens filer, så svaret följer med varje rapport.
            report.insert("has_mods".into(), json!(sample.has_mods));
            // Hytales spelarantal (2026-12-11): spelet saknar Server List
            // Ping, så mastern summerar `who`-svaret ur konsolen — en rad
            // per värld.
            if !sample.who_lines.is_empty() {
                report.insert("who_lines".into(), json!(sample.who_lines));
            }
            insert_network_counters(
                &mut report,
                sample.network_rx_bytes,
                sample.network_tx_bytes,
            );
            if !sample.logs.is_empty() {
                let logs: Vec<Value> = sample
                    .logs
                    .iter()
                    .map(|(ts, text)| json!({ "ts": ts, "text": text }))
                    .collect();
                report.insert("logs".into(), Value::Array(logs));
            }

            match self
                .api
                .report_server(&node_id, &Value::Object(report))
                .await
            {
                Ok(_) => {}
                Err(AgentError::Conflict(body)) => {
                    warn!(server_id = %id, error = %body, "the report was rejected as a replay");
                }
                Err(err) => warn!(server_id = %id, error = %err, "reporting the server failed"),
            }
        }

        // Bara det senaste varvet är sant: en server som stoppats ska inte
        // läsas varje sekund förrän nästa rapport säger ONLINE igen.
        self.online_servers = online;
        self.last_report = Some(Instant::now());
        assigned
    }

    /// Förmågorna som följer med heartbeat/claim. SFTP:s port och
    /// fingeravtryck kommer från SFTP-synken; `tunnel` säger att klienten
    /// finns och är påslagen, inte att hubben redan bekräftat proxyn — det
    /// läget ägs av mastern och syns i panelen som `tunnel_state`.
    fn capabilities(&self) -> NodeCapabilities {
        let mut capabilities = self.sftp_capabilities();
        capabilities
            .features
            .extend(crate::tunnel::capability_features(self.cfg.tunnel.enabled));
        // Mastern äger token: en klient som saknar den kan bara lösas genom
        // att mastern roterar den, så läget rapporteras i hjärtat/claimen
        // (2026-11-27) i stället för att vänta ut TTL:en.
        capabilities.tunnel_token_missing = self
            .tunnel
            .as_ref()
            .is_some_and(TunnelService::token_missing);
        capabilities
    }

    /// Det förra pollens SFTP-synk kom fram till. Utan tjänst (avstängd
    /// eller första pollen ännu inte körd) rapporteras inga förmågor.
    fn sftp_capabilities(&self) -> NodeCapabilities {
        self.sftp
            .as_ref()
            .map(SftpService::capabilities)
            .unwrap_or_default()
    }

    /// Kör SFTP-synken och returnerar det som får rapporteras. Ett fel
    /// loggas och degraderar tjänsten: inga `sftp`-features, ingen ny
    /// värdnyckel — mastern behåller den gamla tills SFTPGo svarar igen.
    async fn refresh_sftp(&mut self) -> NodeCapabilities {
        let Some(node_id) = self.store.state().node_id.clone() else {
            return NodeCapabilities::default();
        };
        let Some(sftp) = self.sftp.as_mut() else {
            return NodeCapabilities::default();
        };

        match sftp.refresh(&node_id, &self.api, &mut self.store).await {
            Ok(()) => sftp.capabilities(),
            Err(err) => {
                warn!(error = %err, "node sftp is unavailable");
                sftp.unavailable();
                NodeCapabilities::default()
            }
        }
    }

    /// Hämtar nodens tunneläga och uppdaterar frpc. Ett fel loggas och
    /// degraderar tjänsten; nästa varv försöker igen. Tidsgränsen håller
    /// tunnelanropet inom underhållsbudgeten så kommandoloopet inte fastnar.
    async fn refresh_tunnel(&mut self) {
        let Some(node_id) = self.store.state().node_id.clone() else {
            return;
        };
        let Some(tunnel) = self.tunnel.as_mut() else {
            return;
        };
        match tokio::time::timeout(
            Duration::from_secs(4),
            tunnel.refresh(&node_id, &self.api, &mut self.store),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(err)) => warn!(error = %err, "node tunnel is unavailable"),
            Err(_) => warn!("refreshing the node tunnel timed out"),
        }
    }

    async fn shutdown_tunnel(&mut self) {
        if let Some(tunnel) = self.tunnel.as_mut() {
            tunnel.shutdown().await;
        }
    }

    /// Tar bort en kvarlämnad frpc-konfiguration (med token) när tunneln är
    /// avstängd i miljön. Katalogen lämnas; den är privat och tom.
    fn remove_disabled_tunnel(&mut self) -> Result<()> {
        if self.cfg.tunnel.enabled {
            return Ok(());
        }
        crate::tunnel::remove_leftovers(&self.cfg.tunnel, &mut self.store)
    }

    fn forget_credential(&mut self) -> Result<()> {
        {
            let state = self.store.state_mut();
            state.node_id = None;
            state.credential = None;
            state.enrollment = None;
        }
        self.store.save()?;
        self.api.set_credential(None);
        Ok(())
    }
}

/// SFTPGo:s admin-lösenord genereras en gång och ligger bara i den privata
/// state-filen. Det är agentens egen credential mot den lokala SFTPGo:n,
/// inte en användarhemlighet.
fn ensure_sftp_admin_password(store: &mut StateStore) -> Result<String> {
    if let Some(password) = store.state().sftp_admin_password.clone() {
        return Ok(password);
    }

    let password = crate::sftp::generate_admin_password();
    store.state_mut().sftp_admin_password = Some(password.clone());
    store.save()?;
    Ok(password)
}

/// Nätverksräknarna (2026-11-20): containerns kumulativa byte, aldrig en
/// hastighet. Ett fält som inte kunde läsas utelämnas — mastern tolkar det
/// som `null` och visar `—` i stället för att hitta på en siffra.
fn insert_network_counters(
    report: &mut serde_json::Map<String, Value>,
    rx: Option<u64>,
    tx: Option<u64>,
) {
    if let Some(value) = rx {
        report.insert("network_rx_bytes".into(), json!(value));
    }
    if let Some(value) = tx {
        report.insert("network_tx_bytes".into(), json!(value));
    }
}

/// Bara en nekad credential ska leda till en ny enrollment. Nätverksfel,
/// konflikter och masterns övriga fel får aldrig kasta bort en credential som
/// fortfarande fungerar.
fn needs_new_credential(err: &AgentError) -> bool {
    matches!(err, AgentError::Unauthorized)
}

/// Loggkursorn i state-filen är en tidsstämpel för en container och ett
/// sekvensnummer för en process. Ett värde som inte är ett tal (en server som
/// bytt körmiljö) läses som "från början" — bufferten är ändå bara 400 rader.
fn log_sequence(cursor: Option<&str>) -> Option<u64> {
    cursor?.parse().ok()
}

/// Får den snabba loggvägen köras? En väg som stängts av efter 404 provas
/// igen efter `CONSOLE_PUSH_RETRY_SECONDS`, så en deploy inte lämnar noden på
/// 10 s-rapporten till nästa omstart.
fn console_push_allowed(enabled: bool, retry_at: Option<Instant>, now: Instant) -> bool {
    if enabled {
        return true;
    }

    retry_at.is_none_or(|at| {
        now.saturating_duration_since(at) >= Duration::from_secs(CONSOLE_PUSH_RETRY_SECONDS)
    })
}

/// Sekunder sedan epoch. Används för att mäta väntetiden efter en avvisad
/// anmälan; någon kronometer behövs inte i state-filen.
fn unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

/// Mastern tillåter högst 300 tecken i ack:ens `message`; ett längre
/// Docker-fel ska trunkeras, inte göra acken ogiltig.
fn ack_message(error: &AgentError) -> String {
    error.to_string().chars().take(300).collect()
}

fn failure(command: &Command, message: &str) -> AckRequest {
    AckRequest {
        lease_token: command.lease_token.clone(),
        success: false,
        result_code: "RUNTIME_ERROR".to_string(),
        message: Some(message.to_string()),
        container_id: None,
    }
}

/// Läser filen i 1 MiB-block så stora servrar inte behöver ligga i minnet.
fn sha256_file(path: &std::path::Path) -> Result<String> {
    use std::io::Read;

    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Mastern verifierar `sha256(payload.command)` i console-acken.
fn sha256_hex(value: &str) -> String {
    Sha256::digest(value.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Serverns katalog, kontrollerad mot data-roten (AGENTS §6): en symlink
/// eller en sökväg som lämnar roten vägras, och en katalog som redan är borta
/// är ett lyckat resultat — därför `None` i stället för ett fel.
fn deletable_server_data(root: &Path, server_id: &str) -> Result<Option<PathBuf>> {
    let candidate = root.join(server_id);
    match std::fs::symlink_metadata(&candidate) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(AgentError::Runtime(format!(
                "server data could not be inspected: {err}"
            )))
        }
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(AgentError::Runtime(
                "the server data directory is a symlink".into(),
            ))
        }
        Ok(metadata) if !metadata.is_dir() => {
            return Err(AgentError::Runtime(
                "the server data path is not a directory".into(),
            ))
        }
        Ok(_) => {}
    }

    let canonical_root = std::fs::canonicalize(root)?;
    let resolved = std::fs::canonicalize(&candidate)?;
    if resolved == canonical_root || !resolved.starts_with(&canonical_root) {
        return Err(AgentError::Runtime(
            "the server data directory escaped the configured root".into(),
        ));
    }
    Ok(Some(resolved))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use super::{
        console_push_allowed, deletable_server_data, insert_network_counters, log_sequence,
        needs_new_credential, sha256_hex, unix_seconds, Agent, CONSOLE_PUSH_RETRY_SECONDS,
    };
    use crate::config::Config;
    use crate::error::AgentError;
    use crate::state::{Enrollment, StateStore};
    use serde_json::Value;

    use crate::test_master::{
        FakeMaster, NEW_CLAIM_CODE, NEW_CREDENTIAL, NEW_REQUEST_ID, REFRESHED_CLAIM_CODE,
    };

    /// Räknarna skickas som råa heltal i byte. Inga `*_bps`-fält och inga
    /// formaterade strängar: mastern räknar hastigheten själv.
    #[test]
    fn the_report_carries_raw_network_counters_only() {
        let mut report = serde_json::Map::new();
        insert_network_counters(&mut report, Some(1_234_567), Some(89_000));

        assert_eq!(
            report.get("network_rx_bytes").and_then(Value::as_u64),
            Some(1_234_567)
        );
        assert_eq!(
            report.get("network_tx_bytes").and_then(Value::as_u64),
            Some(89_000)
        );
        assert!(report.keys().all(|key| !key.ends_with("_bps")));
        assert!(report.values().all(Value::is_u64));
    }

    /// Utan mätning utelämnas fälten helt; mastern visar då `—` i stället för
    /// en nolla som ser ut som mätt trafik.
    #[test]
    fn absent_network_counters_are_omitted() {
        let mut report = serde_json::Map::new();
        insert_network_counters(&mut report, None, None);

        assert!(report.is_empty());
    }

    /// En nod som tagits bort i panelen svarar 401 på nästa heartbeat. Det ska
    /// leda till en ny enrollment — inte till att agenten dör med den sparade
    /// credentialen kvar på disk och startar om i samma 401-loop.
    #[test]
    fn only_a_rejected_credential_requires_a_new_enrollment() {
        assert!(needs_new_credential(&AgentError::Unauthorized));
        assert!(!needs_new_credential(&AgentError::Conflict(
            "replayed".to_string()
        )));
        assert!(!needs_new_credential(&AgentError::Rejected {
            status: 500,
            body: "boom".to_string()
        }));
    }

    /// En temporär state-katalog per test, så testerna aldrig delar
    /// credential eller identity.conf med varandra.
    fn temp_state_dir(label: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!(
            "craftpilot-enroll-{label}-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Noden togs bort i panelen medan agenten var stoppad. Första starten får
    /// 401 på sin sparade credential och ska då själv fil:a en ny anmälan och
    /// skriva ut en ny claim-kod — ingen behöver trycka på "Installera /
    /// Starta" och inget gammalt ärende ligger kvar.
    #[tokio::test]
    async fn a_restart_after_the_node_was_deleted_files_a_new_claim_code() {
        let master = FakeMaster::start().await;
        let state_dir = temp_state_dir("restart-after-delete");
        {
            let mut store = StateStore::open(&state_dir).unwrap();
            store.state_mut().node_id = Some("3d2529cc-26bb-4601-bf21-364e4ce6ee0a".to_string());
            store.state_mut().credential = Some("revoked-credential".to_string());
            store.save().unwrap();
        }

        let mut agent = Agent::new(Config::for_test(master.url(), state_dir.clone())).unwrap();
        agent.start_session().await.unwrap();

        let requests = master.requests();
        assert!(requests
            .iter()
            .any(|request| request.method == "POST" && request.path.ends_with("/heartbeat")));
        assert!(requests
            .iter()
            .any(|request| request.method == "POST" && request.path == "/api/runtime/enrollments"));

        let store = StateStore::open(&state_dir).unwrap();
        assert_eq!(store.state().credential.as_deref(), Some(NEW_CREDENTIAL));
        assert!(store.state().enrollment.is_none());
        // Koden skrevs ut när ärendet fil:ades och togs bort när anslutningen
        // slutfördes: agenten är tillbaka utan att någon klickade på panelen.
        assert!(!state_dir.join("identity.conf").exists());
    }

    /// Ett sparat ärende som mastern inte längre känner igen (avvisat eller
    /// utgånget) svarar 401 på både claim-code och poll. Det får inte stoppa
    /// agenten: ärendet släpps och ett nytt fil:as, annars finns ingen kod att
    /// koppla med — och uppstarten dör i en loop.
    #[tokio::test]
    async fn a_stale_saved_enrollment_is_replaced_by_a_new_claim_code() {
        let master = FakeMaster::start_waiting().await;
        let state_dir = temp_state_dir("stale-enrollment");
        {
            let mut store = StateStore::open(&state_dir).unwrap();
            store.state_mut().enrollment = Some(Enrollment {
                request_id: "forgotten-request".to_string(),
                request_secret: "forgotten-secret".to_string(),
            });
            store.save().unwrap();
        }

        let mut agent = Agent::new(Config::for_test(master.url(), state_dir.clone())).unwrap();
        // Mastern väntar på en ägare, så agenten stannar i poll-loopen: det är
        // läget där den nya koden ska ligga i identity.conf utan att någon har
        // klickat i panelen.
        let waiting =
            tokio::time::timeout(std::time::Duration::from_secs(2), agent.self_enroll()).await;
        assert!(
            waiting.is_err(),
            "agenten ska vänta på en claim, inte avsluta"
        );

        let identity = std::fs::read_to_string(state_dir.join("identity.conf")).unwrap();
        assert!(identity.contains(NEW_CLAIM_CODE), "{identity}");
        let requests = master.requests();
        assert!(requests
            .iter()
            .any(|request| request.path.ends_with("/claim-code")));
        assert!(!requests.iter().any(|request| {
            request.path.contains("forgotten-request") && request.path.ends_with("/poll")
        }));
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.path == "/api/runtime/enrollments")
                .count(),
            1
        );

        let store = StateStore::open(&state_dir).unwrap();
        assert!(store.state().credential.is_none());
        assert_eq!(
            store
                .state()
                .enrollment
                .as_ref()
                .map(|saved| saved.request_id.as_str()),
            Some(NEW_REQUEST_ID)
        );
    }

    /// `delete_server` får bara röra serverns egen katalog: en saknad katalog
    /// är ett lyckat resultat, en symlink avvisas, och inget utanför
    /// data-roten kan nås eftersom server-id:t är en validerad UUID.
    #[test]
    fn deleting_server_data_stays_inside_the_data_root() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let root = std::env::temp_dir().join(format!(
            "craftpilot-cancel-delete-{}-{unique}",
            std::process::id()
        ));
        let id = "096d46aa-4221-4e49-acd9-01624347f131";

        assert_eq!(deletable_server_data(&root, id).unwrap(), None);

        std::fs::create_dir_all(root.join(id)).unwrap();
        std::fs::write(root.join(id).join("server.jar"), b"jar").unwrap();
        let directory = deletable_server_data(&root, id).unwrap().unwrap();
        std::fs::remove_dir_all(&directory).unwrap();
        assert!(!root.join(id).exists());
        assert_eq!(deletable_server_data(&root, id).unwrap(), None);

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&root, root.join(id)).unwrap();
            assert!(deletable_server_data(&root, id).is_err());
            std::fs::remove_file(root.join(id)).unwrap();
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Claim-koden lever 30 min hos mastern. En anmälan som väntar längre ska
    /// få en ny kod automatiskt i stället för att stå utan giltig kod tills
    /// agenten startas om.
    #[tokio::test]
    async fn a_long_waiting_enrollment_renews_its_claim_code() {
        let master = FakeMaster::start_waiting().await;
        let state_dir = temp_state_dir("renew-claim-code");
        let mut cfg = Config::for_test(master.url(), state_dir.clone());
        // Kortare än masterns TTL, så testet inte behöver vänta en halvtimme.
        cfg.claim_code_refresh_seconds = 0;
        let mut agent = Agent::new(cfg).unwrap();

        let waiting =
            tokio::time::timeout(std::time::Duration::from_secs(2), agent.self_enroll()).await;
        assert!(waiting.is_err(), "agenten väntar på en ägare");

        let requests = master.requests();
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.path == "/api/runtime/enrollments")
                .count(),
            1,
            "bara en anmälan: {requests:?}"
        );
        assert!(
            requests
                .iter()
                .any(|request| request.path.contains(NEW_REQUEST_ID)
                    && request.path.ends_with("/claim-code")),
            "koden ska ha förnyats: {requests:?}"
        );
        let identity = std::fs::read_to_string(state_dir.join("identity.conf")).unwrap();
        assert!(
            identity.contains(REFRESHED_CLAIM_CODE),
            "den förnyade koden ska ligga i identity.conf: {identity}"
        );
    }

    /// En sysadmin som avvisar anmälan ska stänga dörren, inte öppna en ny:
    /// agenten får 403 `RUNTIME_NODE_ENROLLMENT_REJECTED` i stället för 401 och
    /// fil:ar då inget ärende. Förut blev det ett nytt ärende per poll och
    /// omstart, så inkorgen fylldes med dubbletter.
    #[tokio::test]
    async fn a_rejected_enrollment_is_not_filed_again() {
        let master = FakeMaster::start_rejecting_claim_code().await;
        let state_dir = temp_state_dir("rejected-enrollment");
        {
            let mut store = StateStore::open(&state_dir).unwrap();
            store.state_mut().enrollment = Some(Enrollment {
                request_id: "rejected-request".to_string(),
                request_secret: "rejected-secret".to_string(),
            });
            store.save().unwrap();
        }

        let mut agent = Agent::new(Config::for_test(master.url(), state_dir.clone())).unwrap();
        let err = agent.self_enroll().await.unwrap_err();
        assert!(matches!(err, AgentError::EnrollmentRejected), "{err}");

        let requests = master.requests();
        assert_eq!(
            requests.len(),
            1,
            "bara claim-code ska ha frågats: {requests:?}"
        );
        assert!(requests[0].path.ends_with("/claim-code"));

        let store = StateStore::open(&state_dir).unwrap();
        assert!(store.state().enrollment.is_none());
        assert!(store.state().enrollment_rejected_at.is_some());
        assert!(!state_dir.join("identity.conf").exists());

        // En omstart får inte heller fil:a något: väntetiden gäller.
        let mut restarted = Agent::new(Config::for_test(master.url(), state_dir.clone())).unwrap();
        let waited = tokio::time::timeout(
            std::time::Duration::from_millis(400),
            restarted.self_enroll(),
        )
        .await;
        assert!(
            waited.is_err(),
            "agenten ska vänta ut avvisningen, inte fråga igen"
        );
        assert_eq!(master.requests().len(), 1, "ingen ny request efter omstart");
    }

    /// Avvisningen är inte en permanent spärr: när väntetiden gått får agenten
    /// fråga igen, men då med ett enda nytt ärende.
    #[tokio::test]
    async fn a_rejected_enrollment_is_retried_after_the_wait() {
        let master = FakeMaster::start().await;
        let state_dir = temp_state_dir("rejected-wait-over");
        {
            let mut store = StateStore::open(&state_dir).unwrap();
            store.state_mut().enrollment_rejected_at = Some(unix_seconds().saturating_sub(10));
            store.save().unwrap();
        }

        let mut cfg = Config::for_test(master.url(), state_dir.clone());
        cfg.enrollment_rejected_retry_seconds = 1;
        let mut agent = Agent::new(cfg).unwrap();
        agent.self_enroll().await.unwrap();

        let requests = master.requests();
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.path == "/api/runtime/enrollments")
                .count(),
            1,
            "exakt ett nytt ärende: {requests:?}"
        );
        let store = StateStore::open(&state_dir).unwrap();
        assert_eq!(store.state().credential.as_deref(), Some(NEW_CREDENTIAL));
        assert!(
            store.state().enrollment_rejected_at.is_none(),
            "ett godkänt ärende rensar spärren"
        );
    }

    /// Mastern kan också svara `rejected` på själva poll:en. Även den vägen
    /// ska stänga utan ett nytt ärende.
    #[tokio::test]
    async fn a_poll_that_reports_a_rejection_stops_without_a_new_request() {
        let master = FakeMaster::start_rejecting_poll().await;
        let state_dir = temp_state_dir("rejected-poll");
        {
            let mut store = StateStore::open(&state_dir).unwrap();
            store.state_mut().enrollment = Some(Enrollment {
                request_id: "rejected-request".to_string(),
                request_secret: "rejected-secret".to_string(),
            });
            store.save().unwrap();
        }

        let mut agent = Agent::new(Config::for_test(master.url(), state_dir.clone())).unwrap();
        let err = agent.self_enroll().await.unwrap_err();
        assert!(matches!(err, AgentError::EnrollmentRejected), "{err}");

        let requests = master.requests();
        assert!(requests
            .iter()
            .any(|request| request.path.ends_with("/poll")));
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.path == "/api/runtime/enrollments")
                .count(),
            0,
            "ingen ny anmälan: {requests:?}"
        );
        let store = StateStore::open(&state_dir).unwrap();
        assert!(store.state().enrollment.is_none());
        assert!(store.state().enrollment_rejected_at.is_some());
    }

    #[test]
    fn console_ack_digest_matches_the_master_contract() {
        assert_eq!(
            sha256_hex(""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let digest = sha256_hex("say hello");
        assert_eq!(digest.len(), 64);
        assert!(digest.chars().all(|ch| ch.is_ascii_hexdigit()));
        assert_ne!(digest, sha256_hex("say hello "));
    }

    /// En 404 stänger av den snabba konsolvägen i en minut — inte för all
    /// framtid. Utan omförsöket låg en nod kvar på 10 s-rapporten efter en
    /// deploy som tillfälligt svarade 404.
    #[test]
    fn the_console_cursor_of_a_process_is_a_sequence_number() {
        assert_eq!(log_sequence(Some("12")), Some(12));
        // En container-cursor är en tidsstämpel och läses som "från början".
        assert_eq!(log_sequence(Some("2026-01-01T00:00:00Z")), None);
        assert_eq!(log_sequence(None), None);
    }

    #[test]
    fn the_fast_console_path_is_retried_after_a_404() {
        let now = Instant::now();

        assert!(console_push_allowed(true, None, now));
        // Avstängd utan tidigare försök (t.ex. efter en omstart): prova.
        assert!(console_push_allowed(false, None, now));
        assert!(!console_push_allowed(
            false,
            Some(now - Duration::from_secs(5)),
            now
        ));
        assert!(console_push_allowed(
            false,
            Some(now - Duration::from_secs(CONSOLE_PUSH_RETRY_SECONDS)),
            now
        ));
    }
}
