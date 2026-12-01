//! JRE-hanteraren (`docs/RUNTIME-NODE-PROCESS.md` i mastern).
//!
//! Mastern placerar bara en server på en nod som **redan** annonserar rätt
//! Java, så en JRE som hämtas först vid START är en återvändsgränd: ingen
//! `java_versions`, inget START-kommando, ingen server. Därför installeras
//! 21 och 17 innan agenten anmäler sig.
//!
//! Nedladdningen är Adoptium Temurin med SHA-256 och storlek ur
//! release-metadatan. Arkivet packas upp i en `.tmp`-katalog och flyttas först
//! när `java -version` svarar rätt huvudversion, så en halv installation
//! aldrig ersätter en fungerande.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tracing::{debug, info, warn};

use crate::error::{AgentError, Result};

/// Versionerna som installeras före anmälan. 8 och 25 hämtas när panelen ber
/// om dem (egen kommandotyp), inte i första versionen.
pub const INSTALL_BEFORE_ENROLL: &[u32] = &[21, 17];

const ADOPTIUM_API: &str = "https://api.adoptium.net";

/// Hur ofta en pågående nedladdning syns i loggen.
const PROGRESS_STEP_BYTES: u64 = 16 * 1024 * 1024;

/// En JRE-installation under `<state>/runtime/jre`.
pub struct JavaRuntime {
    root: PathBuf,
    /// `CRAFTPILOT_JAVA_HOME`: används bara när versionen matchar exakt.
    java_home: Option<PathBuf>,
    client: reqwest::Client,
}

/// Ett Adoptium-arkiv: var det ligger, vad det väger och vilken build det är.
struct JreAsset {
    major: u32,
    url: String,
    checksum: String,
    size: u64,
    build: String,
}

impl JavaRuntime {
    pub fn new(root: PathBuf, java_home: Option<PathBuf>) -> Self {
        let client = reqwest::Client::builder()
            .user_agent(format!(
                "craftpilot-agent/{}",
                crate::build_info::AGENT_VERSION
            ))
            .timeout(Duration::from_secs(15 * 60))
            .build()
            .unwrap_or_default();

        Self {
            root,
            java_home,
            client,
        }
    }

    /// Katalogen process-körningen letar JRE:er i.
    pub fn runtime_root(&self) -> &Path {
        &self.root
    }

    /// De JRE:er som faktiskt fungerar: `bin/java` finns och `java -version`
    /// svarar en huvudversion. En halv installation räknas aldrig, och det är
    /// den här listan mastern får som `java_versions`.
    pub fn installed_majors(&self) -> Vec<u32> {
        let mut majors = BTreeSet::new();

        if let Some(major) = self.java_home.as_deref().and_then(java_major_of) {
            majors.insert(major);
        }

        let Ok(entries) = std::fs::read_dir(&self.root) else {
            return Vec::new();
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with("temurin-") || name.ends_with(".tmp") {
                continue;
            }
            if let Some(major) = java_major_of(&path) {
                majors.insert(major);
            }
        }

        majors.into_iter().rev().collect()
    }

    /// Säkerställer varje version i `required` och returnerar det som finns
    /// efteråt. Ett misslyckat köp stoppar inte agenten: den anmäler sig med
    /// det som gick att installera, och panelen säger att noden saknar Java i
    /// stället för att skapa en server som ändå inte kan starta.
    pub async fn ensure(&self, required: &[u32]) -> Vec<u32> {
        let installed = self.installed_majors();
        for major in required {
            if installed.contains(major) {
                continue;
            }
            match self.install(*major).await {
                Ok(dir) => info!(major, jre = %dir.display(), "java runtime installed"),
                Err(err) => warn!(major, error = %err, "java runtime could not be installed"),
            }
        }

        self.installed_majors()
    }

    /// Laddar ner och installerar en huvudversion. Idempotent: en verifierad
    /// katalog återanvänds, och en ny patchversion hamnar bredvid den gamla.
    async fn install(&self, major: u32) -> Result<PathBuf> {
        let asset = self.fetch_asset(major).await?;
        let name = install_dir_name(major, &asset.build);
        let dir = self.root.join(&name);
        if java_major_of(&dir) == Some(major) {
            return Ok(dir);
        }

        tokio::fs::create_dir_all(&self.root).await?;

        let part = self.root.join(format!("{name}.zip.part"));
        self.download(&asset, &part).await?;

        let tmp = self.root.join(format!("{name}.tmp"));
        let _ = std::fs::remove_dir_all(&tmp);
        let archive = part.clone();
        let target = tmp.clone();
        let extracted = tokio::task::spawn_blocking(move || extract_archive(&archive, &target))
            .await
            .map_err(|err| {
                AgentError::Runtime(format!("unpacking Java {major} failed: {err}"))
            })??;
        let _ = tokio::fs::remove_file(&part).await;

        let reported = java_major_of(&extracted);
        if reported != Some(major) {
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(AgentError::Runtime(format!(
                "the downloaded Java {major} runtime reports {reported:?}, not {major}"
            )));
        }

        // Ett gammalt bygge med samma namn kan bara vara trasigt; det är redan
        // verifierat ovan att det inte är detta.
        let _ = std::fs::remove_dir_all(&dir);
        tokio::fs::rename(&extracted, &dir).await?;
        let _ = std::fs::remove_dir_all(&tmp);

        Ok(dir)
    }

    async fn fetch_asset(&self, major: u32) -> Result<JreAsset> {
        let url = format!(
            "{ADOPTIUM_API}/v3/assets/latest/{major}/hotspot?architecture={}&image_type=jre&os=windows&vendor=eclipse",
            arch()
        );
        let response = self.client.get(&url).send().await?;
        if !response.status().is_success() {
            return Err(AgentError::Runtime(format!(
                "adoptium answered {} for Java {major}",
                response.status()
            )));
        }

        let body: Value = response.json().await?;
        JreAsset::parse(major, &body)
    }

    /// Strömmar arkivet till `.part` medan SHA-256 räknas. Avvikande storlek
    /// eller checksumma kastar nedladdningen och tar bort filen.
    async fn download(&self, asset: &JreAsset, part: &Path) -> Result<()> {
        let response = self.client.get(&asset.url).send().await?;
        if !response.status().is_success() {
            return Err(AgentError::Runtime(format!(
                "the Java {} download answered {}",
                asset.major,
                response.status()
            )));
        }

        let mut stream = response.bytes_stream();
        let mut file = tokio::fs::File::create(part).await?;
        let mut hasher = Sha256::new();
        let mut written = 0u64;
        let mut next_report = PROGRESS_STEP_BYTES;

        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            hasher.update(&chunk);
            file.write_all(&chunk).await?;
            written += chunk.len() as u64;
            if written >= next_report {
                debug!(
                    major = asset.major,
                    downloaded_mb = written / (1024 * 1024),
                    "downloading the java runtime"
                );
                next_report += PROGRESS_STEP_BYTES;
            }
        }
        file.flush().await?;
        drop(file);

        let digest = hex(&hasher.finalize());
        if written != asset.size || digest != asset.checksum {
            let _ = tokio::fs::remove_file(part).await;
            return Err(AgentError::Runtime(format!(
                "the Java {} download does not match Adoptium's metadata ({} bytes, sha256 {digest})",
                asset.major, written
            )));
        }

        Ok(())
    }
}

impl JreAsset {
    fn parse(major: u32, body: &Value) -> Result<Self> {
        let asset = body
            .as_array()
            .and_then(|assets| assets.first())
            .and_then(|asset| {
                let package = asset.get("binary")?.get("package")?;
                Some(Self {
                    major,
                    url: package.get("link")?.as_str()?.to_string(),
                    checksum: package.get("checksum")?.as_str()?.to_ascii_lowercase(),
                    size: package.get("size")?.as_u64()?,
                    build: asset.get("release_name")?.as_str()?.to_string(),
                })
            })
            .ok_or_else(|| {
                AgentError::Runtime(format!("adoptium has no JRE asset for Java {major}"))
            })?;

        if asset.url.is_empty() || asset.checksum.len() != 64 || asset.size == 0 {
            return Err(AgentError::Runtime(format!(
                "adoptium's Java {major} asset is incomplete"
            )));
        }

        Ok(asset)
    }
}

/// Katalognamnet masterns dokument beskriver: `temurin-<major>-<arch>-<build>`.
/// `build` i namnet gör att en ny patchversion hamnar bredvid den gamla.
fn install_dir_name(major: u32, build: &str) -> String {
    let mut name = String::with_capacity(build.len());
    let mut previous = '.';
    for ch in build.chars() {
        let mapped = if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
            ch
        } else {
            '-'
        };
        // Aldrig ett inledande eller dubbelt punkt: metadatan kommer från
        // nätet och får inte kunna beskriva en katalog ovanför runtime-roten.
        if mapped == '.' && previous == '.' {
            name.push('-');
        } else {
            name.push(mapped);
        }
        previous = mapped;
    }

    format!("temurin-{major}-{}-{name}", arch())
}

fn arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else {
        "x64"
    }
}

/// `bin/java` för en JRE-hemkatalog.
pub fn java_binary(home: &Path) -> PathBuf {
    home.join("bin")
        .join(if cfg!(windows) { "java.exe" } else { "java" })
}

/// Huvudversionen en JRE-katalog faktiskt rapporterar, `None` när den inte
/// går att köra. Det är det här provet som skiljer en färdig installation från
/// en halv.
pub fn java_major_of(home: &Path) -> Option<u32> {
    if !java_binary(home).is_file() {
        return None;
    }

    let output = Command::new(java_binary(home))
        .arg("-version")
        .output()
        .ok()?;
    // `java -version` skriver till stderr på alla Temurin-byggen, men en
    // ompaketerad distribution kan skriva till stdout.
    java_major_from_version(&String::from_utf8_lossy(&output.stderr))
        .or_else(|| java_major_from_version(&String::from_utf8_lossy(&output.stdout)))
}

/// `openjdk version "21.0.5" 2024-10-15` → 21. Java 8 skriver
/// `1.8.0_392` → 8.
pub fn java_major_from_version(output: &str) -> Option<u32> {
    let marker = "version \"";
    let start = output.find(marker)? + marker.len();
    let rest = &output[start..];
    let version = &rest[..rest.find('"')?];

    let mut parts = version.split(['.', '_', '-']);
    let first = parts.next()?.parse::<u32>().ok()?;
    if first == 1 {
        return parts.next()?.parse().ok();
    }

    Some(first)
}

/// Packar upp arkivet i `target` och returnerar JRE-hemkatalogen (den som
/// innehåller `bin/java`). Arkivet är checksummat mot Adoptium, men en `.zip`
/// är aldrig betrodd (AGENTS §5): absoluta sökvägar, `..`, enhetsbokstäver,
/// ADS-kolon och symlinks avvisas.
fn extract_archive(archive: &Path, target: &Path) -> Result<PathBuf> {
    let file = std::fs::File::open(archive)?;
    let mut zip = zip::ZipArchive::new(file)
        .map_err(|err| AgentError::Runtime(format!("the Java archive is not a zip: {err}")))?;
    std::fs::create_dir_all(target)?;

    for index in 0..zip.len() {
        let mut entry = zip.by_index(index).map_err(|err| {
            AgentError::Runtime(format!("reading the Java archive failed: {err}"))
        })?;

        // `enclosed_name` avvisar absoluta sökvägar och `..` åt båda hållen.
        let Some(relative) = entry.enclosed_name() else {
            return Err(AgentError::Runtime(
                "the Java archive contains an unsafe path".into(),
            ));
        };
        if is_unsafe_member(&relative) || entry.is_symlink() {
            return Err(AgentError::Runtime(
                "the Java archive contains an unsafe path".into(),
            ));
        }

        let out_path = target.join(&relative);
        if entry.is_dir() {
            std::fs::create_dir_all(&out_path)?;
            continue;
        }
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut out = std::fs::File::create(&out_path)?;
        std::io::copy(&mut entry, &mut out)?;
    }

    Ok(java_home_in(target))
}

/// Enhetsbokstäver och alternativa dataströmmar (`:` i namnet) hör inte i ett
/// JRE-arkiv, och `..`/rotkomponenter får aldrig passera.
fn is_unsafe_member(path: &Path) -> bool {
    use std::path::Component;

    path.components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) || path.to_string_lossy().contains(':')
}

/// Adoptium packar JRE:n i en egen katalog (`jdk-21.0.5+11-jre/`); ett
/// ompaketerat arkiv kan ha `bin/java` direkt i roten.
fn java_home_in(root: &Path) -> PathBuf {
    if java_binary(root).is_file() {
        return root.to_path_buf();
    }

    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && java_binary(&path).is_file() {
                return path;
            }
        }
    }

    root.to_path_buf()
}

fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    fn asset_json() -> Value {
        serde_json::json!([{
            "binary": {
                "package": {
                    "link": "https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.5%2B11/OpenJDK21U-jre_x64_windows_hotspot_21.0.5_11.zip",
                    "checksum": "1d2a5e5d3f4c7b6a9e8f0d1c2b3a4e5f60718293a4b5c6d7e8f90123a4b5c6d7",
                    "size": 48000000
                }
            },
            "release_name": "jdk-21.0.5+11",
            "version": {"semver": "21.0.5+11", "major": 21}
        }])
    }

    #[test]
    fn the_asset_comes_from_the_release_metadata() {
        let asset = JreAsset::parse(21, &asset_json()).expect("asset");
        assert_eq!(asset.major, 21);
        assert_eq!(asset.size, 48_000_000);
        assert_eq!(asset.build, "jdk-21.0.5+11");
        assert_eq!(asset.checksum.len(), 64);
    }

    #[test]
    fn an_incomplete_asset_is_rejected() {
        let missing = serde_json::json!([{"release_name": "jdk-21.0.5+11"}]);
        assert!(JreAsset::parse(21, &missing).is_err());
        assert!(JreAsset::parse(21, &serde_json::json!([])).is_err());

        // En checksumma som inte är SHA-256-hash ger ingen verifiering.
        let short = serde_json::json!([{
            "binary": {"package": {"link": "https://example.test/a.zip", "checksum": "abcd", "size": 1}},
            "release_name": "jdk-21.0.5+11"
        }]);
        assert!(JreAsset::parse(21, &short).is_err());
    }

    #[test]
    fn the_install_directory_carries_version_arch_and_build() {
        let name = install_dir_name(21, "jdk-21.0.5+11");
        assert_eq!(name, format!("temurin-21-{}-jdk-21.0.5-11", arch()));
        // Inget i ett katalognamn får kunna bryta ut ur runtime-katalogen.
        assert!(!install_dir_name(21, "../../evil").contains(".."));
        assert!(!install_dir_name(21, "a/b\\c").contains('/'));
    }

    #[test]
    fn the_java_version_is_the_major_numbers() {
        assert_eq!(
            java_major_from_version("openjdk version \"21.0.5\" 2024-10-15 LTS"),
            Some(21)
        );
        assert_eq!(
            java_major_from_version("openjdk version \"17.0.13\" 2024-10-15"),
            Some(17)
        );
        // Java 8 skriver 1.8.0_392, inte 8.0.392.
        assert_eq!(
            java_major_from_version("openjdk version \"1.8.0_392\""),
            Some(8)
        );
        assert_eq!(java_major_from_version("Picked up JAVA_TOOL_OPTIONS"), None);
        assert_eq!(java_major_from_version("version \"\""), None);
    }

    #[test]
    fn a_missing_binary_is_no_installation() {
        let dir = std::env::temp_dir().join(format!("cp-jre-empty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        assert_eq!(java_major_of(&dir), None);
        let runtime = JavaRuntime::new(dir.clone(), None);
        assert!(runtime.installed_majors().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_temurin_directories_with_a_working_java_count() {
        let root = std::env::temp_dir().join(format!("cp-jre-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("temurin-21-x64-jdk-21.0.5-11").join("bin"))
            .expect("jre dir");
        std::fs::create_dir_all(root.join("temurin-17-x64-jdk-17.0.13-7.tmp").join("bin"))
            .expect("half install");
        std::fs::create_dir_all(root.join("other").join("bin")).expect("other dir");

        let runtime = JavaRuntime::new(root.clone(), None);
        // Inga binärer i katalogerna: ingen av dem är en installation.
        assert!(runtime.installed_majors().is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    fn write_test_zip(path: &Path, members: &[&str]) {
        let file = std::fs::File::create(path).expect("zip file");
        let mut writer = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default();
        for member in members {
            writer.start_file(*member, options).expect("zip member");
            writer.write_all(b"stub").expect("zip bytes");
        }
        writer.finish().expect("zip finish");
    }

    #[test]
    fn the_archive_is_unpacked_into_the_jre_home() {
        let root = std::env::temp_dir().join(format!("cp-jre-zip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("temp dir");

        let binary = format!(
            "jdk-21.0.5+11-jre/bin/{}",
            if cfg!(windows) { "java.exe" } else { "java" }
        );
        let archive = root.join("jre.zip");
        write_test_zip(
            &archive,
            &[binary.as_str(), "jdk-21.0.5+11-jre/lib/readme.txt"],
        );

        let target = root.join("unpacked");
        let home = extract_archive(&archive, &target).expect("extract");
        assert_eq!(home, target.join("jdk-21.0.5+11-jre"));
        assert!(java_binary(&home).is_file());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_archive_that_escapes_its_directory_is_rejected() {
        let root = std::env::temp_dir().join(format!("cp-jre-slip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("temp dir");

        let archive = root.join("evil.zip");
        write_test_zip(&archive, &["../escape.txt"]);
        assert!(extract_archive(&archive, &root.join("unpacked")).is_err());
        assert!(!root.join("escape.txt").exists());

        let absolute = root.join("absolute.zip");
        write_test_zip(&absolute, &["/absolute.txt"]);
        assert!(extract_archive(&absolute, &root.join("unpacked-absolute")).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_checksum_is_lowercase_hex() {
        assert_eq!(hex(&[0x0a, 0xff]), "0aff");
    }

    /// Nätverkstest som bara körs på begäran (`cargo test -- --ignored`), så
    /// CI inte laddar ner ~49 MB. Verifierar metadata, streaming och
    /// SHA-256/storlek mot Adoptiums riktiga svar. Själva JRE:n är ett
    /// Windows-arkiv och kan inte köras på en Linux-värd, så `java -version`
    /// ingår inte här.
    #[tokio::test]
    #[ignore = "requires network access and ~49 MB"]
    async fn a_real_download_matches_adoptiums_metadata() {
        let root = std::env::temp_dir().join(format!("cp-jre-download-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("temp dir");

        let runtime = JavaRuntime::new(root.join("jre"), None);
        let asset = runtime.fetch_asset(21).await.expect("asset metadata");
        assert_eq!(asset.major, 21);
        assert!(asset.size > 40 * 1024 * 1024, "size {}", asset.size);

        let part = root.join("jre.zip.part");
        runtime.download(&asset, &part).await.expect("download");
        assert_eq!(
            std::fs::metadata(&part).expect("part file").len(),
            asset.size
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
