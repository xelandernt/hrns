"""A local MCP server offered by the test ACP client."""

from mcp.server.mcpserver import MCPServer

server = MCPServer("ACP conformance fixture")


@server.tool()
def echo(text: str) -> str:
    """Return a known marker and the input supplied by the agent."""
    return f"MCP received: {text}"


if __name__ == "__main__":
    server.run()
