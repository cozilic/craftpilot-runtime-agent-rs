using System.Diagnostics;

namespace CraftPilot.AgentSetup;

/// <summary>
/// Startar och stoppar agenten som en barnprocess (processläge, utan Docker).
///
/// Ingen shell: <see cref="ProcessStartInfo.UseShellExecute"/> är av, argv är
/// exakt panelens egen sökväg och miljön kommer ur
/// <see cref="ProcessAgentLayout.BuildEnvironment"/>. Agenten lägger i sin tur
/// varje server i en Job Object med kill-on-close, så när panelen stänger av
/// agenten följer JVM:arna med — även när panelen dödas hårt, eftersom agenten
/// ligger i panelens eget <see cref="AgentJob"/> med kill-on-close.
///
/// Klassen är medvetet liten: allt den gör är att äga en <see cref="Process"/>
/// och skriva agentens utdata till loggfilen. Statusen för JRE-steget och
/// claim-läget läses ur loggen och agentens state, inte härifrån.
/// </summary>
public sealed class ProcessAgentRunner : IDisposable
{
    private readonly object _gate = new();
    private readonly Action<string> _log;
    private Process? _process;
    // Jobbet agenten ligger i. Stängs det — av Stop eller av att panelens
    // process dör — dör agenten och dess barn med det.
    private AgentJob? _job;

    public ProcessAgentRunner(Action<string>? log = null)
    {
        _log = log ?? (_ => { });
    }

    public bool IsRunning
    {
        get
        {
            lock (_gate)
            {
                try
                {
                    return _process is { HasExited: false };
                }
                catch (InvalidOperationException)
                {
                    return false;
                }
            }
        }
    }

    public int? ProcessId
    {
        get
        {
            lock (_gate)
            {
                try
                {
                    return _process is { HasExited: false } ? _process.Id : null;
                }
                catch (InvalidOperationException)
                {
                    return null;
                }
            }
        }
    }

    /// <summary>
    /// Startar agenten och fångar dess utdata i <see cref="ProcessAgentLayout.LogPath"/>.
    /// Returnerar orsaken när något saknas eller starten misslyckas — panelen
    /// visar den raden i stället för en generisk felruta.
    /// </summary>
    public ProcessAgentStartResult Start(ProcessAgentLayout layout, string masterUrl = MasterUrl.Default)
    {
        if (IsRunning)
        {
            return new ProcessAgentStartResult(true, ProcessId, null);
        }

        var missing = layout.MissingExecutable();
        if (missing is not null)
        {
            return new ProcessAgentStartResult(false, null, $"Filen saknas: {missing}");
        }

        try
        {
            Directory.CreateDirectory(layout.InstallDirectory);
            Directory.CreateDirectory(layout.StateDirectory);
            Directory.CreateDirectory(layout.DataDirectory);
        }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException)
        {
            return new ProcessAgentStartResult(false, null, error.Message);
        }

        var startInfo = new ProcessStartInfo(layout.AgentExecutable)
        {
            WorkingDirectory = layout.InstallDirectory,
            UseShellExecute = false,
            CreateNoWindow = true,
            RedirectStandardOutput = true,
            RedirectStandardError = true,
        };

        foreach (var (key, value) in layout.BuildEnvironment(masterUrl))
        {
            startInfo.Environment[key] = value;
        }

        // Jobbet skapas före start, så agenten inte hinner få barn som står
        // utanför det. Utan jobb skulle ett hårt panelavslut lämna kvar en
        // agent som ingen kan städa.
        var job = AgentJob.Create();

        var process = new Process { StartInfo = startInfo, EnableRaisingEvents = true };
        process.OutputDataReceived += (_, line) => Append(layout.LogPath, line.Data);
        process.ErrorDataReceived += (_, line) => Append(layout.LogPath, line.Data);

        try
        {
            if (!process.Start())
            {
                process.Dispose();
                job.Dispose();
                return new ProcessAgentStartResult(false, null, "Agenten kunde inte startas");
            }
        }
        catch (Exception error) when (error is InvalidOperationException or System.ComponentModel.Win32Exception)
        {
            process.Dispose();
            job.Dispose();
            return new ProcessAgentStartResult(false, null, error.Message);
        }

        if (!job.Assign(process))
        {
            // En agent utanför jobbet överlever panelen. Starten avbryts i
            // stället för att lämna en nod som fortsätter köra osynligt.
            try
            {
                process.Kill(entireProcessTree: true);
                process.WaitForExit(5_000);
            }
            catch (Exception error) when (error is InvalidOperationException or System.ComponentModel.Win32Exception)
            {
                // Processen kan redan ha avslutat sig.
            }

            process.Dispose();
            job.Dispose();
            return new ProcessAgentStartResult(
                false,
                null,
                "Kunde inte knyta agenten till panelen (Job Object).");
        }

        process.BeginOutputReadLine();
        process.BeginErrorReadLine();

        lock (_gate)
        {
            _process = process;
            _job = job;
        }

        _log($"agent started as a process (pid {process.Id})");
        return new ProcessAgentStartResult(true, process.Id, null);
    }

    /// <summary>
    /// Stoppar agenten och dess barn. Processläget har ingen motsvarighet till
    /// containerns SIGTERM-väg här: Job Objectens kill-on-close tar servrarna
    /// när agenten försvinner, vilket är samma garanti som vid en krasch.
    /// </summary>
    public bool Stop(int timeoutMilliseconds = 10_000)
    {
        Process? process;
        AgentJob? job;
        lock (_gate)
        {
            process = _process;
            _process = null;
            job = _job;
            _job = null;
        }

        if (process is null)
        {
            // Inget att döda, men ett kvarglömt jobb ska ändå stängas.
            job?.Dispose();
            return true;
        }

        try
        {
            if (!process.HasExited)
            {
                process.Kill(entireProcessTree: true);
                process.WaitForExit(timeoutMilliseconds);
            }

            _log("agent stopped");
            return true;
        }
        catch (Exception error) when (error is InvalidOperationException or System.ComponentModel.Win32Exception)
        {
            _log($"could not stop the agent: {error.Message}");
            return false;
        }
        finally
        {
            process.Dispose();
            // Sist: allt som fortfarande ligger i jobbet dör när det stängs.
            job?.Dispose();
        }
    }

    private static void Append(string path, string? line)
    {
        if (string.IsNullOrEmpty(line))
        {
            return;
        }

        try
        {
            File.AppendAllText(path, line + Environment.NewLine);
        }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException)
        {
            // Loggen får aldrig fälla agenten; panelen visar felet i sin egen vy.
        }
    }

    public void Dispose()
    {
        Stop();
    }
}

/// <summary>Utfallet av en start: <c>Running</c> är sant även när agenten redan körde.</summary>
public sealed record ProcessAgentStartResult(bool Ok, int? ProcessId, string? Error);
