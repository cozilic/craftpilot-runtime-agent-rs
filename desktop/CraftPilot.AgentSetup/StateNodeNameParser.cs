using System.Text.Json;

namespace CraftPilot.AgentSetup;

/// <summary>
/// Nodnamnet ur agentens <c>state.json</c>. Agenten sparar namnet som mastern
/// skickar i claim-svaret (<c>node_settings.name</c>) i sin privata state-fil,
/// så det finns kvar även när loggen rullat vidare.
///
/// Loggen räcker inte som enda källa: agenten skriver <c>node_name=</c> bara
/// när namnet ändras (och vid start), så en långkörande agent har tappat raden
/// ur panelens <c>--tail 300</c> — och panelen visade datornamnet i stället för
/// nodens namn.
/// </summary>
public static class StateNodeNameParser
{
    /// <summary>
    /// Läser det top-level-fält agenten skriver. Saknat, tomt, fel typ eller
    /// en trasig fil ger <c>null</c>, så panelen kan falla tillbaka på loggen.
    /// </summary>
    public static string? Extract(string? json)
    {
        if (string.IsNullOrWhiteSpace(json))
        {
            return null;
        }

        try
        {
            using var document = JsonDocument.Parse(json);
            if (document.RootElement.ValueKind != JsonValueKind.Object ||
                !document.RootElement.TryGetProperty("node_name", out var value) ||
                value.ValueKind != JsonValueKind.String)
            {
                return null;
            }

            var name = value.GetString()?.Trim();
            return string.IsNullOrEmpty(name) ? null : name;
        }
        catch (JsonException)
        {
            return null;
        }
    }
}
