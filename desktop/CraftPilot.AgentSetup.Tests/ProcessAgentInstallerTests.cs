using System.Net;
using System.Security.Cryptography;

using CraftPilot.AgentSetup;

namespace CraftPilot.AgentSetup.Tests;

/// <summary>
/// Nedladdningen av agentens binärer. Testerna rör inget nätverk: de läser
/// release-json, SHA256SUMS och filhuvuden, som är de delar som avgör om en
/// nedladdad fil får bli körbar.
/// </summary>
public sealed class ProcessAgentInstallerTests
{
    private const string ReleaseJson = """
        {
          "tag_name": "v0.18.0",
          "html_url": "https://github.com/cozilic/craftpilot-runtime-agent-rs/releases/tag/v0.18.0",
          "assets": [
            {
              "name": "CraftPilot.AgentSetup.exe",
              "browser_download_url": "https://github.com/cozilic/craftpilot-runtime-agent-rs/releases/download/v0.18.0/CraftPilot.AgentSetup.exe"
            },
            {
              "name": "craftpilot-agent.exe",
              "browser_download_url": "https://github.com/cozilic/craftpilot-runtime-agent-rs/releases/download/v0.18.0/craftpilot-agent.exe"
            },
            {
              "name": "frpc.exe",
              "browser_download_url": "https://github.com/cozilic/craftpilot-runtime-agent-rs/releases/download/v0.18.0/frpc.exe"
            },
            {
              "name": "frp-LICENSE.txt",
              "browser_download_url": "https://github.com/cozilic/craftpilot-runtime-agent-rs/releases/download/v0.18.0/frp-LICENSE.txt"
            },
            {
              "name": "SHA256SUMS",
              "browser_download_url": "https://github.com/cozilic/craftpilot-runtime-agent-rs/releases/download/v0.18.0/SHA256SUMS"
            }
          ]
        }
        """;

    [Fact]
    public void TryParseRelease_reads_the_two_binaries_and_the_checksums()
    {
        var ok = ProcessAgentInstaller.TryParseRelease(ReleaseJson, out var release, out var error);

        Assert.True(ok, error);
        Assert.Equal("v0.18.0", release.Tag);
        Assert.EndsWith("/v0.18.0/craftpilot-agent.exe", release.AgentUrl);
        Assert.EndsWith("/v0.18.0/frpc.exe", release.FrpcUrl);
        Assert.EndsWith("/v0.18.0/SHA256SUMS", release.ChecksumsUrl);
        Assert.Equal(
            "https://github.com/cozilic/craftpilot-runtime-agent-rs/releases/tag/v0.18.0",
            release.ReleaseUrl);
    }

    [Fact]
    public void TryParseRelease_rejects_a_release_without_the_agent_binary()
    {
        const string json = """
            {
              "tag_name": "v0.18.0",
              "html_url": "https://github.com/cozilic/craftpilot-runtime-agent-rs/releases/tag/v0.18.0",
              "assets": [
                {
                  "name": "frpc.exe",
                  "browser_download_url": "https://github.com/cozilic/craftpilot-runtime-agent-rs/releases/download/v0.18.0/frpc.exe"
                },
                {
                  "name": "SHA256SUMS",
                  "browser_download_url": "https://github.com/cozilic/craftpilot-runtime-agent-rs/releases/download/v0.18.0/SHA256SUMS"
                }
              ]
            }
            """;

        Assert.False(ProcessAgentInstaller.TryParseRelease(json, out _, out var error));
        Assert.Contains("craftpilot-agent.exe", error, StringComparison.Ordinal);
    }

    [Fact]
    public void TryParseRelease_rejects_files_outside_the_repository()
    {
        const string json = """
            {
              "tag_name": "v0.18.0",
              "html_url": "https://github.com/cozilic/craftpilot-runtime-agent-rs/releases/tag/v0.18.0",
              "assets": [
                {
                  "name": "craftpilot-agent.exe",
                  "browser_download_url": "https://evil.example.com/craftpilot-agent.exe"
                },
                {
                  "name": "frpc.exe",
                  "browser_download_url": "https://github.com/cozilic/craftpilot-runtime-agent-rs/releases/download/v0.18.0/frpc.exe"
                },
                {
                  "name": "SHA256SUMS",
                  "browser_download_url": "https://github.com/cozilic/craftpilot-runtime-agent-rs/releases/download/v0.18.0/SHA256SUMS"
                }
              ]
            }
            """;

        Assert.False(ProcessAgentInstaller.TryParseRelease(json, out _, out _));
        Assert.False(ProcessAgentInstaller.TryParseRelease("inte json", out _, out _));
        Assert.False(ProcessAgentInstaller.TryParseRelease(null, out _, out _));
    }

    [Fact]
    public void SHA256SUMS_hashes_are_read_for_both_binaries()
    {
        // Samma form som `sha256sum` skriver i release-jobbet.
        const string agentHash = "1111111111111111111111111111111111111111111111111111111111111111";
        const string frpcHash = "2222222222222222222222222222222222222222222222222222222222222222";
        var sums = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  CraftPilot.AgentSetup.exe\n" +
            agentHash + " *craftpilot-agent.exe\n" +
            frpcHash + "  frpc.exe\n";

        Assert.Equal(agentHash, PanelUpdater.ParseChecksum(sums, ProcessAgentInstaller.AgentFileName));
        Assert.Equal(frpcHash, PanelUpdater.ParseChecksum(sums, ProcessAgentInstaller.FrpcFileName));
    }

    [Fact]
    public void HashFile_returns_the_hex_digest_in_lower_case()
    {
        var path = TempFile();
        try
        {
            File.WriteAllText(path, "hello");
            Assert.Equal(
                "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824",
                ProcessAgentInstaller.HashFile(path));
        }
        finally
        {
            File.Delete(path);
        }
    }

    [Fact]
    public void LooksLikeWindowsExe_needs_the_MZ_header()
    {
        var exe = TempFile();
        var zip = TempFile();
        var empty = TempFile();
        try
        {
            File.WriteAllBytes(exe, [0x4D, 0x5A, 0x00, 0x00]);
            File.WriteAllBytes(zip, [0x50, 0x4B, 0x03, 0x04]);
            File.WriteAllBytes(empty, []);

            Assert.True(ProcessAgentInstaller.LooksLikeWindowsExe(exe));
            Assert.False(ProcessAgentInstaller.LooksLikeWindowsExe(zip));
            Assert.False(ProcessAgentInstaller.LooksLikeWindowsExe(empty));
        }
        finally
        {
            File.Delete(exe);
            File.Delete(zip);
            File.Delete(empty);
        }
    }

    [Fact]
    public async Task InstallAsync_rejects_a_relative_install_directory_without_touching_the_network()
    {
        var result = await new ProcessAgentInstaller().InstallAsync("Agent");

        Assert.False(result.Ok);
        Assert.Contains("absolut", result.Error ?? string.Empty, StringComparison.Ordinal);
    }

    [Fact]
    public async Task InstallReleaseAsync_writes_both_files_when_the_hashes_match()
    {
        var directory = TempDirectory();
        try
        {
            var agent = "MZ-agent"u8.ToArray();
            var frpc = "MZ-frpc"u8.ToArray();
            var sums = $"{Hash(agent)}  craftpilot-agent.exe\n{Hash(frpc)}  frpc.exe\n";
            var installer = new ProcessAgentInstaller(Stub(ReleaseStub(agent, frpc, sums)));

            var result = await installer.InstallReleaseAsync(directory, Release());

            Assert.True(result.Ok, result.Error);
            Assert.Equal("v1.0.0", result.Tag);
            Assert.Equal(agent, File.ReadAllBytes(Path.Combine(directory, ProcessAgentInstaller.AgentFileName)));
            Assert.Equal(frpc, File.ReadAllBytes(Path.Combine(directory, ProcessAgentInstaller.FrpcFileName)));
            Assert.Empty(Directory.GetFiles(directory, "*" + ProcessAgentInstaller.DownloadExtension));
        }
        finally
        {
            Directory.Delete(directory, true);
        }
    }

    [Fact]
    public async Task InstallReleaseAsync_leaves_nothing_behind_when_the_checksum_is_wrong()
    {
        var directory = TempDirectory();
        try
        {
            var agent = "MZ-agent"u8.ToArray();
            // SHA256SUMS påstår en annan hash än filen har: då får inget bytas.
            var sums = $"{new string('a', 64)}  craftpilot-agent.exe\n{Hash("MZ-frpc"u8.ToArray())}  frpc.exe\n";
            var installer = new ProcessAgentInstaller(Stub(ReleaseStub(agent, "MZ-frpc"u8.ToArray(), sums)));

            var result = await installer.InstallReleaseAsync(directory, Release());

            Assert.False(result.Ok);
            Assert.Contains("craftpilot-agent.exe", result.Error ?? string.Empty, StringComparison.Ordinal);
            Assert.False(File.Exists(Path.Combine(directory, ProcessAgentInstaller.AgentFileName)));
            Assert.False(File.Exists(Path.Combine(directory, ProcessAgentInstaller.FrpcFileName)));
            Assert.Empty(Directory.GetFiles(directory, "*" + ProcessAgentInstaller.DownloadExtension));
        }
        finally
        {
            Directory.Delete(directory, true);
        }
    }

    [Fact]
    public async Task InstallReleaseAsync_keeps_the_existing_binaries_when_the_download_fails()
    {
        var directory = TempDirectory();
        try
        {
            var agentPath = Path.Combine(directory, ProcessAgentInstaller.AgentFileName);
            var frpcPath = Path.Combine(directory, ProcessAgentInstaller.FrpcFileName);
            File.WriteAllBytes(agentPath, "MZ-old-agent"u8.ToArray());
            File.WriteAllBytes(frpcPath, "MZ-old-frpc"u8.ToArray());

            var installer = new ProcessAgentInstaller(Stub(request =>
                request.RequestUri!.AbsolutePath.EndsWith("/SHA256SUMS", StringComparison.Ordinal)
                    ? Text($"{new string('b', 64)}  craftpilot-agent.exe\n{new string('c', 64)}  frpc.exe\n")
                    : new HttpResponseMessage(HttpStatusCode.InternalServerError)));

            var result = await installer.InstallReleaseAsync(directory, Release());

            Assert.False(result.Ok);
            Assert.Equal("MZ-old-agent"u8.ToArray(), File.ReadAllBytes(agentPath));
            Assert.Equal("MZ-old-frpc"u8.ToArray(), File.ReadAllBytes(frpcPath));
        }
        finally
        {
            Directory.Delete(directory, true);
        }
    }

    [Fact]
    public async Task InstallReleaseAsync_refuses_a_release_without_a_checksum_for_the_agent()
    {
        var directory = TempDirectory();
        try
        {
            var frpc = "MZ-frpc"u8.ToArray();
            var installer = new ProcessAgentInstaller(Stub(request =>
                request.RequestUri!.AbsolutePath.EndsWith("/SHA256SUMS", StringComparison.Ordinal)
                    ? Text($"{Hash(frpc)}  frpc.exe\n")
                    : Bytes(frpc)));

            var result = await installer.InstallReleaseAsync(directory, Release());

            Assert.False(result.Ok);
            Assert.Contains("SHA256SUMS", result.Error ?? string.Empty, StringComparison.Ordinal);
            Assert.False(File.Exists(Path.Combine(directory, ProcessAgentInstaller.FrpcFileName)));
        }
        finally
        {
            Directory.Delete(directory, true);
        }
    }

    private static ProcessAgentInstaller.ReleaseBinaries Release()
    {
        const string baseUrl =
            "https://github.com/cozilic/craftpilot-runtime-agent-rs/releases/download/v1.0.0";
        return new ProcessAgentInstaller.ReleaseBinaries(
            "v1.0.0",
            "https://github.com/cozilic/craftpilot-runtime-agent-rs/releases/tag/v1.0.0",
            $"{baseUrl}/craftpilot-agent.exe",
            $"{baseUrl}/frpc.exe",
            $"{baseUrl}/SHA256SUMS");
    }

    private static Func<HttpRequestMessage, HttpResponseMessage> ReleaseStub(
        byte[] agent,
        byte[] frpc,
        string checksums) => request => request.RequestUri!.AbsolutePath switch
        {
            var path when path.EndsWith("/SHA256SUMS", StringComparison.Ordinal) => Text(checksums),
            var path when path.EndsWith("/craftpilot-agent.exe", StringComparison.Ordinal) => Bytes(agent),
            var path when path.EndsWith("/frpc.exe", StringComparison.Ordinal) => Bytes(frpc),
            _ => new HttpResponseMessage(HttpStatusCode.NotFound),
        };

    private static string Hash(byte[] bytes) =>
        Convert.ToHexString(SHA256.HashData(bytes)).ToLowerInvariant();

    private static HttpMessageHandler Stub(Func<HttpRequestMessage, HttpResponseMessage> respond) =>
        new StubHandler(respond);

    private static HttpResponseMessage Text(string body) =>
        new(HttpStatusCode.OK) { Content = new StringContent(body) };

    private static HttpResponseMessage Bytes(byte[] body) =>
        new(HttpStatusCode.OK) { Content = new ByteArrayContent(body) };

    private static string TempDirectory()
    {
        var path = Path.Combine(Path.GetTempPath(), $"craftpilot-binaries-{Guid.NewGuid():N}");
        Directory.CreateDirectory(path);
        return path;
    }

    private static string TempFile() =>
        Path.Combine(Path.GetTempPath(), $"craftpilot-test-{Guid.NewGuid():N}.bin");

    private sealed class StubHandler(Func<HttpRequestMessage, HttpResponseMessage> respond)
        : HttpMessageHandler
    {
        protected override Task<HttpResponseMessage> SendAsync(
            HttpRequestMessage request,
            CancellationToken cancellationToken) => Task.FromResult(respond(request));
    }
}
