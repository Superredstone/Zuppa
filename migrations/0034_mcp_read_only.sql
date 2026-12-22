-- Read-only tokens can only use the MCP tools that change nothing.
ALTER TABLE mcp_tokens ADD COLUMN read_only BOOLEAN NOT NULL DEFAULT false;
