using System.Diagnostics;

namespace CraftPilot.AgentSetup;

/// <summary>
/// Startar och stoppar agenten som en barnprocess (processläge, utan Docker).
///
/// Ingen shell: <see cref="ProcessStartInfo.UseShellExecute"/> är av, argv är
/// exakt panelens egen sökväg och miljön kommer ur
/// <see cref="ProcessAgentLayout.BuildEnvironment"/>. Agenten lägger i sin tur
/// varje server i en Job Object med kill-on-close, så när panelen stänger av
/// agenten följer JVM:arna med.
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

        var process = new Process { StartInfo = startInfo, EnableRaisingEvents = true };
        process.OutputDataReceived += (_, line) => Append(layout.LogPath, line.Data);
        process.ErrorDataReceived += (_, line) => Append(layout.LogPath, line.Data);

        try
        {
            if (!process.Start())
            {
                process.Dispose();
                return new ProcessAgentStartResult(false, null, "Agenten kunde inte startas");
            }
        }
        catch (Exception error) when (error is InvalidOperationException or System.ComponentModel.Win32Exception)
        {
            process.Dispose();
            return new ProcessAgentStartResult(false, null, error.Message);
        }

        process.BeginOutputReadLine();
        process.BeginErrorReadLine();

        lock (_gate)
        {
            _process = process;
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
        lock (_gate)
        {
            process = _process;
            _process = null;
        }

        if (process is null)
        {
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
