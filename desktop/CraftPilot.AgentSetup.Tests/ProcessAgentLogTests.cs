using CraftPilot.AgentSetup;

namespace CraftPilot.AgentSetup.Tests;

/// <summary>
/// Processlägets status kommer ur agentens egen logg (tracing-format på en rad).
/// Tolkningen är ren, så den testas utan agent, utan processer och utan filer.
/// </summary>
public sealed class ProcessAgentLogTests
{
    private const string JavaAvailable =
        "2026-12-01T10:00:05.120000Z  INFO craftpilot_agent::agent: java runtimes available " +
        "java_versions=[21, 17] runtime=C:\\state\\runtime\\jre\r\n";

    [Fact]
    public void Java_versions_are_read_from_the_availability_line()
    {
        var parsed = ProcessAgentLog.Parse(JavaAvailable);

        Assert.Equal(new[] { 21, 17 }, parsed.JavaMajors);
        Assert.False(parsed.JavaFailed);
    }

    [Fact]
    public void A_failed_download_is_visible_even_without_versions()
    {
        var parsed = ProcessAgentLog.Parse(
            "2026-12-01T10:00:06.000000Z  WARN craftpilot_agent::java: " +
            "java runtime could not be installed major=17 error=adoptium answered 503\r\n");

        Assert.Empty(parsed.JavaMajors);
        Assert.True(parsed.JavaFailed);
    }

    [Fact]
    public void An_empty_log_says_nothing()
    {
        var parsed = ProcessAgentLog.Parse(string.Empty);

        Assert.Same(ProcessAgentLog.Empty.ClaimCode, parsed.ClaimCode);
        Assert.Empty(parsed.JavaMajors);
        Assert.Equal(TunnelStates.Unknown, parsed.TunnelState);
        Assert.False(parsed.EnrollmentCompleted);
    }

    [Fact]
    public void A_pending_claim_code_is_returned_with_the_node_name()
    {
        var parsed = ProcessAgentLog.Parse(
            "2026-12-01T10:00:10.000000Z  INFO craftpilot_agent::agent: filing an enrollment request\r\n" +
            "2026-12-01T10:00:10.100000Z  INFO craftpilot_agent::agent: claim_code=CP-ABCDE-FGHJK " +
            "claim_expires_at=2026-12-01T10:30:00Z\r\n");

        Assert.Equal("CP-ABCDE-FGHJK", parsed.ClaimCode);
        Assert.False(parsed.EnrollmentCompleted);
        Assert.Null(parsed.NodeName);
    }

    [Fact]
    public void Enrollment_completed_clears_the_old_code()
    {
        var parsed = ProcessAgentLog.Parse(
            "2026-12-01T10:00:10.100000Z  INFO craftpilot_agent::agent: claim_code=CP-ABCDE-FGHJK\r\n" +
            "2026-12-01T10:05:00.000000Z  INFO craftpilot_agent::agent: enrollment completed\r\n" +
            "2026-12-01T10:05:00.100000Z  INFO craftpilot_agent::agent: node name node_name=Spelkällaren\r\n");

        Assert.Null(parsed.ClaimCode);
        Assert.True(parsed.EnrollmentCompleted);
        Assert.Equal("Spelkällaren", parsed.NodeName);
    }

    [Fact]
    public void A_code_printed_after_a_completed_enrollment_is_pending_again()
    {
        var parsed = ProcessAgentLog.Parse(
            "2026-12-01T10:05:00.000000Z  INFO craftpilot_agent::agent: enrollment completed\r\n" +
            "2026-12-01T11:00:00.000000Z  INFO craftpilot_agent::agent: claim_code=CP-NEW01-ABCDE\r\n");

        Assert.Equal("CP-NEW01-ABCDE", parsed.ClaimCode);
        Assert.False(parsed.EnrollmentCompleted);
    }

    [Fact]
    public void Tunnel_is_running_after_frpc_started()
    {
        var parsed = ProcessAgentLog.Parse(
            "2026-12-01T10:06:00.000000Z  INFO craftpilot_agent::tunnel: frpc started pid=4321 bin=C:\\Agent\\frpc.exe\r\n");

        Assert.Equal(TunnelStates.Running, parsed.TunnelState);
    }

    [Fact]
    public void The_latest_tunnel_event_wins()
    {
        var parsed = ProcessAgentLog.Parse(
            "2026-12-01T10:06:00.000000Z  INFO craftpilot_agent::tunnel: frpc started pid=4321\r\n" +
            "2026-12-01T10:40:00.000000Z  INFO craftpilot_agent::tunnel: tunnel is off: stopped frpc and removed its config\r\n");

        Assert.Equal(TunnelStates.Off, parsed.TunnelState);
    }

    [Fact]
    public void A_crashed_or_missing_frpc_is_an_error()
    {
        Assert.Equal(
            TunnelStates.Failed,
            ProcessAgentLog.Parse("2026-12-01T10:06:00.000000Z  WARN craftpilot_agent::tunnel: frpc exited code=1\r\n")
                .TunnelState);

        Assert.Equal(
            TunnelStates.Failed,
            ProcessAgentLog.Parse("ERROR craftpilot_agent: could not start C:\\Agent\\frpc.exe (is frpc installed?)\r\n")
                .TunnelState);
    }
}
