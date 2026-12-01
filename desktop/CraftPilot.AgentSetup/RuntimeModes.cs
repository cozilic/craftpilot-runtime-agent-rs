namespace CraftPilot.AgentSetup;

/// <summary>
/// Hur panelen kör agenten: som en Docker-container (standard, oförändrat
/// beteende) eller som en vanlig barnprocess på datorn utan Docker Desktop.
///
/// Läget sparas i panelens inställningsfil. Det styr vilka kort panelen visar
/// och vilken väg åtgärderna tar i <see cref="AgentSetupService"/>; själva
/// agenten vet redan vilket läge den kör i via <c>CRAFTPILOT_RUNTIME_KIND</c>.
/// </summary>
public static class RuntimeModes
{
    public const string Docker = "docker";
    public const string Process = "process";

    /// <summary>Tomt eller okänt värde blir Docker — samma beteende som före valet fanns.</summary>
    public static string Normalize(string? value) =>
        string.Equals(value?.Trim(), Process, StringComparison.OrdinalIgnoreCase) ? Process : Docker;

    public static bool IsProcess(string? value) => Normalize(value) == Process;
}
