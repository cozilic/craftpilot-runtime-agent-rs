using CraftPilot.AgentSetup;

namespace CraftPilot.AgentSetup.Tests;

public sealed class PanelSettingsNodeNameTests
{
    [Fact]
    public void SaveNodeName_survives_other_saves_and_a_new_store()
    {
        var path = Path.Combine(Path.GetTempPath(), $"cp-panel-{Guid.NewGuid():N}.json");
        try
        {
            var store = new PanelSettingsStore(path);
            store.SaveNodeName("Familjedator");
            store.SaveInterval(UpdateCheckIntervals.Weekly);

            var reopened = new PanelSettingsStore(path);

            Assert.Equal("Familjedator", reopened.Load().NodeName);
            Assert.Equal(UpdateCheckIntervals.Weekly, reopened.Load().UpdateCheckInterval);
        }
        finally
        {
            File.Delete(path);
        }
    }

    [Fact]
    public void SaveNodeName_clears_the_value_for_an_empty_name()
    {
        var path = Path.Combine(Path.GetTempPath(), $"cp-panel-{Guid.NewGuid():N}.json");
        try
        {
            var store = new PanelSettingsStore(path);
            store.SaveNodeName("Familjedator");

            store.SaveNodeName("   ");

            Assert.Null(store.Load().NodeName);
        }
        finally
        {
            File.Delete(path);
        }
    }
}
