using CraftPilot.AgentSetup;

namespace CraftPilot.AgentSetup.Tests;

public sealed class StateNodeNameParserTests
{
    [Fact]
    public void Extract_reads_the_name_the_master_sent()
    {
        const string state = """
            {
              "node_id": "3f2b1c",
              "node_name": "Familjedator",
              "credential": "secret",
              "heartbeat_sequence": 42
            }
            """;

        Assert.Equal("Familjedator", StateNodeNameParser.Extract(state));
    }

    [Fact]
    public void Extract_trims_surrounding_whitespace()
    {
        Assert.Equal("Silk song", StateNodeNameParser.Extract("""{"node_name":"  Silk song  "}"""));
    }

    [Fact]
    public void Extract_returns_null_when_the_state_has_no_usable_name()
    {
        Assert.Null(StateNodeNameParser.Extract("""{"node_id":"3f2b1c"}"""));
        Assert.Null(StateNodeNameParser.Extract("""{"node_name":""}"""));
        Assert.Null(StateNodeNameParser.Extract("""{"node_name":"   "}"""));
        Assert.Null(StateNodeNameParser.Extract("""{"node_name":null}"""));
        Assert.Null(StateNodeNameParser.Extract("""{"node_name":42}"""));
    }

    [Fact]
    public void Extract_returns_null_for_a_broken_or_empty_file()
    {
        Assert.Null(StateNodeNameParser.Extract("not json"));
        Assert.Null(StateNodeNameParser.Extract("[]"));
        Assert.Null(StateNodeNameParser.Extract(string.Empty));
        Assert.Null(StateNodeNameParser.Extract(null));
    }
}
