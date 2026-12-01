using System.Net.Http;
using System.Security.Cryptography;
using System.Text.Json;

namespace CraftPilot.AgentSetup;

/// <summary>
/// Hämtar agentens två binärer från repots senaste GitHub-release och lägger
/// dem i panelens installationsmapp.
///
/// Processläget startar <c>craftpilot-agent.exe</c> och <c>frpc.exe</c> direkt
/// från disken, så filerna måste finnas lokalt innan läget går att använda.
/// Nedladdningen kontrolleras mot release-filens SHA256SUMS innan något hamnar
/// på plats: en utbytt eller halv fil ska aldrig bli körbar. Bara https-URL:er i
/// det här repots release-mapp godtas, och en fil som inte börjar med MZ tas
/// bort.
///
/// Ingen process och ingen shell: HTTP och filskrivning i panelens egen mapp.
/// </summary>
public sealed class ProcessAgentInstaller
{
    public const string AgentFileName = ProcessAgentLayout.AgentExecutableName;
    public const string FrpcFileName = ProcessAgentLayout.FrpcExecutableName;
    public const string ChecksumsFileName = PanelUpdater.ChecksumsFileName;

    internal const string DownloadExtension = ".download";

    // Binärerna är 10–20 MB. Taket finns för att en trasig eller fientlig
    // nedladdning inte ska kunna fylla disken medan panelen väntar.
    private const long MaxBytes = 200L * 1024 * 1024;

    private const string LatestReleaseUrl =
        "https://api.github.com/repos/cozilic/craftpilot-runtime-agent-rs/releases/latest";

    private readonly HttpClient _http;

    public ProcessAgentInstaller() : this(null)
    {
    }

    /// <summary>Testkonstruktor: testerna matar in en stubad handler i stället för nätet.</summary>
    internal ProcessAgentInstaller(HttpMessageHandler? handler)
    {
        _http = new HttpClient(handler ?? new HttpClientHandler())
        {
            Timeout = TimeSpan.FromMinutes(10),
        };
    }

    public sealed record ReleaseBinaries(
        string Tag,
        string ReleaseUrl,
        string AgentUrl,
        string FrpcUrl,
        string ChecksumsUrl);

    public sealed record InstallResult(bool Ok, string? Error, string? Tag, string? ReleaseUrl, string Output);

    /// <summary>
    /// Läser senaste releasen och lägger binärerna på plats. Allt som rör
    /// filerna gör <see cref="InstallReleaseAsync"/>.
    /// </summary>
    public async Task<InstallResult> InstallAsync(string installDirectory, CancellationToken ct = default)
    {
        // Mappen kontrolleras före nätanropet: en felaktig sökväg ska aldrig
        // kosta en hämtning mot GitHub.
        if (!IsAbsoluteDirectory(installDirectory))
        {
            return Fail("Installationsmappen måste vara en absolut sökväg.");
        }

        ReleaseBinaries release;
        try
        {
            var releaseJson = await GetStringAsync(LatestReleaseUrl, ct);
            if (!TryParseRelease(releaseJson, out release, out var parseError))
            {
                return Fail(parseError);
            }
        }
        catch (OperationCanceledException) when (ct.IsCancellationRequested)
        {
            throw;
        }
        catch (TaskCanceledException)
        {
            return Fail("GitHub svarade inte i tid.");
        }
        catch (HttpRequestException ex)
        {
            return Fail($"Hämtningen misslyckades: {ex.Message}");
        }

        return await InstallReleaseAsync(installDirectory, release, ct);
    }

    /// <summary>
    /// Laddar ner båda binärerna, jämför SHA-256 med SHA256SUMS och flyttar dem
    /// till <paramref name="installDirectory"/> först när båda stämt.
    /// </summary>
    internal async Task<InstallResult> InstallReleaseAsync(
        string installDirectory,
        ReleaseBinaries release,
        CancellationToken ct = default)
    {
        if (!IsAbsoluteDirectory(installDirectory))
        {
            return Fail("Installationsmappen måste vara en absolut sökväg.");
        }

        var agentPath = Path.Combine(installDirectory, AgentFileName);
        var frpcPath = Path.Combine(installDirectory, FrpcFileName);
        var pending = new[] { agentPath + DownloadExtension, frpcPath + DownloadExtension };
        var lines = new List<string>();

        try
        {
            var checksums = await GetStringAsync(release.ChecksumsUrl, ct);
            var agentHash = PanelUpdater.ParseChecksum(checksums, AgentFileName);
            var frpcHash = PanelUpdater.ParseChecksum(checksums, FrpcFileName);
            if (agentHash is null || frpcHash is null)
            {
                var missing = agentHash is null ? AgentFileName : FrpcFileName;
                return Fail($"SHA256SUMS saknar {missing}, filerna laddades inte ner.");
            }

            Directory.CreateDirectory(installDirectory);
            lines.Add($"Release {release.Tag}: hämtar {AgentFileName} och {FrpcFileName}.");

            var files = new[]
            {
                (Name: AgentFileName, Url: release.AgentUrl, Target: agentPath, Hash: agentHash),
                (Name: FrpcFileName, Url: release.FrpcUrl, Target: frpcPath, Hash: frpcHash),
            };

            foreach (var file in files)
            {
                var temp = file.Target + DownloadExtension;
                var (hash, bytes) = await DownloadAsync(file.Url, temp, ct);
                if (!string.Equals(hash, file.Hash, StringComparison.OrdinalIgnoreCase))
                {
                    return Fail($"Kontrollsumman för {file.Name} stämde inte, filen laddades inte ner.", lines);
                }

                if (!LooksLikeWindowsExe(temp))
                {
                    return Fail($"{file.Name} är inte en Windows-exe, filen laddades inte ner.", lines);
                }

                // Först här får filen rätt namn i installationsmappen. Går det
                // inte (t.ex. för att agenten kör) ligger den gamla kvar.
                File.Move(temp, file.Target, overwrite: true);
                lines.Add($"{file.Name}: {bytes} byte, SHA-256 stämmer.");
            }

            return new InstallResult(
                true,
                null,
                release.Tag,
                release.ReleaseUrl,
                string.Join(Environment.NewLine, lines));
        }
        catch (OperationCanceledException) when (ct.IsCancellationRequested)
        {
            throw;
        }
        catch (TaskCanceledException)
        {
            return Fail("GitHub svarade inte i tid.", lines);
        }
        catch (HttpRequestException ex)
        {
            return Fail($"Hämtningen misslyckades: {ex.Message}", lines);
        }
        catch (InvalidDataException ex)
        {
            return Fail(ex.Message, lines);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            return Fail($"Kunde inte skriva i installationsmappen: {ex.Message}", lines);
        }
        finally
        {
            foreach (var path in pending)
            {
                TryDelete(path);
            }
        }
    }

    /// <summary>
    /// Läser version och nedladdnings-URL:er ur GitHubs release-svar. Bara
    /// filer som ligger i det här repots release-mapp godtas, och namnen måste
    /// vara exakt de panelen startar.
    /// </summary>
    public static bool TryParseRelease(string? json, out ReleaseBinaries release, out string error)
    {
        release = null!;
        error = "GitHub svarade med ett oväntat format.";
        if (string.IsNullOrWhiteSpace(json))
        {
            return false;
        }

        try
        {
            using var document = JsonDocument.Parse(json);
            var root = document.RootElement;
            var tag = root.TryGetProperty("tag_name", out var tagValue) ? tagValue.GetString() : null;
            var releaseUrl = root.TryGetProperty("html_url", out var urlValue) ? urlValue.GetString() : null;
            if (string.IsNullOrWhiteSpace(tag) || !PanelUpdater.IsGitHubReleaseUrl(releaseUrl))
            {
                error = "GitHub-releasen saknar version eller länk.";
                return false;
            }

            string? agent = null;
            string? frpc = null;
            string? checksums = null;
            if (root.TryGetProperty("assets", out var assets) && assets.ValueKind == JsonValueKind.Array)
            {
                foreach (var asset in assets.EnumerateArray())
                {
                    var name = asset.TryGetProperty("name", out var nameValue) ? nameValue.GetString() : null;
                    var url = asset.TryGetProperty("browser_download_url", out var downloadValue)
                        ? downloadValue.GetString()
                        : null;
                    if (!PanelUpdater.IsGitHubDownloadUrl(url))
                    {
                        continue;
                    }

                    if (string.Equals(name, AgentFileName, StringComparison.Ordinal))
                    {
                        agent = url;
                    }
                    else if (string.Equals(name, FrpcFileName, StringComparison.Ordinal))
                    {
                        frpc = url;
                    }
                    else if (string.Equals(name, ChecksumsFileName, StringComparison.Ordinal))
                    {
                        checksums = url;
                    }
                }
            }

            if (agent is null || frpc is null || checksums is null)
            {
                error = $"Releasen saknar {AgentFileName}, {FrpcFileName} eller {ChecksumsFileName}.";
                return false;
            }

            release = new ReleaseBinaries(tag!, releaseUrl!, agent, frpc, checksums);
            error = string.Empty;
            return true;
        }
        catch (JsonException)
        {
            return false;
        }
    }

    /// <summary>SHA-256 för en fil, gemener och hex — samma form som SHA256SUMS.</summary>
    public static string HashFile(string path)
    {
        using var stream = File.OpenRead(path);
        using var sha = SHA256.Create();
        return Convert.ToHexString(sha.ComputeHash(stream)).ToLowerInvariant();
    }

    /// <summary>Sant när filen börjar med MZ, dvs. är en Windows-exe.</summary>
    public static bool LooksLikeWindowsExe(string path)
    {
        using var stream = File.OpenRead(path);
        Span<byte> header = stackalloc byte[2];
        return stream.Read(header) == 2 && header[0] == (byte)'M' && header[1] == (byte)'Z';
    }

    private static HttpRequestMessage CreateRequest(string url)
    {
        var request = new HttpRequestMessage(HttpMethod.Get, url);
        request.Headers.Add("User-Agent", $"CraftPilot-AgentSetup/{PanelVersion.Current}");
        request.Headers.Add("Accept", "application/vnd.github+json, application/octet-stream");
        return request;
    }

    private async Task<string> GetStringAsync(string url, CancellationToken ct)
    {
        using var request = CreateRequest(url);
        using var response = await _http.SendAsync(request, ct);
        EnsureSuccess(response);
        return await response.Content.ReadAsStringAsync(ct);
    }

    /// <summary>
    /// Laddar ner filen och räknar SHA-256 medan den skrivs, så den aldrig
    /// behöver läsas om från disken innan kontrollen.
    /// </summary>
    private async Task<(string Hash, long Bytes)> DownloadAsync(
        string url,
        string destination,
        CancellationToken ct)
    {
        using var request = CreateRequest(url);
        using var response = await _http.SendAsync(request, HttpCompletionOption.ResponseHeadersRead, ct);
        EnsureSuccess(response);

        var declared = response.Content.Headers.ContentLength;
        if (declared > MaxBytes)
        {
            throw new InvalidDataException($"Filen är större än panelen tar emot ({MaxBytes} byte).");
        }

        using var hash = IncrementalHash.CreateHash(HashAlgorithmName.SHA256);
        await using var source = await response.Content.ReadAsStreamAsync(ct);
        await using var target = File.Create(destination);

        var buffer = new byte[81920];
        long received = 0;
        int read;
        while ((read = await source.ReadAsync(buffer, ct)) > 0)
        {
            received += read;
            if (received > MaxBytes)
            {
                throw new InvalidDataException($"Filen är större än panelen tar emot ({MaxBytes} byte).");
            }

            hash.AppendData(buffer, 0, read);
            await target.WriteAsync(buffer.AsMemory(0, read), ct);
        }

        return (Convert.ToHexString(hash.GetHashAndReset()).ToLowerInvariant(), received);
    }

    private static bool IsAbsoluteDirectory(string? path) =>
        !string.IsNullOrWhiteSpace(path) && Path.IsPathFullyQualified(path);

    private static void EnsureSuccess(HttpResponseMessage response)
    {
        if (!response.IsSuccessStatusCode)
        {
            throw new HttpRequestException($"GitHub svarade HTTP {(int)response.StatusCode}.");
        }
    }

    private static void TryDelete(string path)
    {
        try
        {
            if (File.Exists(path))
            {
                File.Delete(path);
            }
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            // En kvarglömd .download-fil skrivs över nästa gång.
        }
    }

    private static InstallResult Fail(string error, IEnumerable<string>? lines = null) =>
        new(false, error, null, null, lines is null ? string.Empty : string.Join(Environment.NewLine, lines));
}
