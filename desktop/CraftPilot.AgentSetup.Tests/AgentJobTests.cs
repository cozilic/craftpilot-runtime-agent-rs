using System.Diagnostics;

using Xunit;

namespace CraftPilot.AgentSetup.Tests;

// Jobbet är det som tar agenten med sig när panelen dödas hårt (Aktivitets-
// hanteraren, en krasch). Testerna använder ett riktigt barn (ping) i stället
// för agenten, så de prövar Windows-beteendet och inte bara våra egna flaggor.
public sealed class AgentJobTests
{
    [Fact]
    public void Jobbet_dodar_barnet_nar_handtaget_stangs()
    {
        using var child = StartLongRunningChild();
        using (var job = AgentJob.Create())
        {
            Assert.True(job.IsActive, "jobbet kunde inte skapas");
            Assert.True(job.Assign(child), "barnet kunde inte läggas i jobbet");
            Assert.False(child.HasExited, "barnet hann avsluta innan jobbet stängdes");
        }

        Assert.True(
            child.WaitForExit(5_000),
            "barnet överlevde att jobbets handtag stängdes");
    }

    [Fact]
    public void Assign_pa_en_avslutad_process_ger_falskt()
    {
        using var child = Process.Start(new ProcessStartInfo(ComSpec)
        {
            Arguments = "/c exit",
            UseShellExecute = false,
            CreateNoWindow = true,
        })!;
        child.WaitForExit(10_000);

        using var job = AgentJob.Create();

        Assert.False(job.Assign(child));
    }

    private static string ComSpec =>
        Environment.GetEnvironmentVariable("COMSPEC") ?? "cmd.exe";

    private static Process StartLongRunningChild() =>
        Process.Start(new ProcessStartInfo(ComSpec)
        {
            // ping lever i knappt 30 sekunder utan konsol — länge nog att
            // jobbet hinner stängas medan barnet kör.
            Arguments = "/c ping -n 30 127.0.0.1 > nul",
            UseShellExecute = false,
            CreateNoWindow = true,
        })!;
}
