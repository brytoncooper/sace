# SACE Server & MCP Client Setup

`sace-server` serves one or more repositories over Streamable HTTP MCP (`/v1/repos/{repo}/mcp`), REST, SSE `/events`, and Prometheus `/metrics` from a single lightweight process (~12 MB idle RAM).

## 1. Build & Register a Repository

```bash
cargo build --release -p sace-server
cargo build --release --manifest-path adapters/rs/Cargo.toml
(cd adapters/ts && npm ci && npm run build)

mkdir -p ~/.sace/bin ~/.sace/data ~/.sace/logs
cp target/release/sace-server ~/.sace/bin/
cp adapters/rs/target/release/sace-adapter-rs ~/.sace/bin/

~/.sace/bin/sace-server repo register \
  --data-dir ~/.sace/data \
  --id myrepo \
  --root /abs/path/to/myrepo \
  --adapter rust=$HOME/.sace/bin/sace-adapter-rs \
  --adapter typescript=$(which node),/abs/path/to/sace/adapters/ts/dist/index.js \
  --adapter python=$(which python3),-B,/abs/path/to/sace/adapters/py/sace_adapter_py.py \
  --adapter php=$(which php),/abs/path/to/sace/adapters/php/bin/sace-adapter-php \
  --adapter markdown=builtin \
  --import --agent setup
```

Mint a scoped Bearer token (saved once; never commit tokens to Git):

```bash
~/.sace/bin/sace-server token create \
  --data-dir ~/.sace/data \
  --agent local-mcp \
  --role admin \
  --repo '*'
```

## 2. Run `sace-server`

Local loopback HTTP (behind Bearer auth):

```bash
~/.sace/bin/sace-server serve \
  --bind 127.0.0.1:8443 \
  --data-dir ~/.sace/data \
  --insecure-http \
  --workers 4 \
  --lease-ms 3600000
```

For networked / multi-VM deployments, replace `--insecure-http` with `--cert cert.pem --key key.pem` (and optionally `--client-ca ca.pem` for mTLS).

## 3. Connect MCP Clients (Streamable HTTP)

Endpoint: `http://127.0.0.1:8443/v1/repos/myrepo/mcp`

### Claude Code (`~/.claude.json`)
```json
{
  "mcpServers": {
    "sace": {
      "type": "http",
      "url": "http://127.0.0.1:8443/v1/repos/myrepo/mcp",
      "headers": {
        "Authorization": "Bearer <YOUR_TOKEN>"
      }
    }
  }
}
```

### Cursor (`~/.cursor/mcp.json`) & Antigravity (`~/.gemini/config/mcp_config.json`)
```json
{
  "mcpServers": {
    "sace": {
      "url": "http://127.0.0.1:8443/v1/repos/myrepo/mcp",
      "headers": {
        "Authorization": "Bearer <YOUR_TOKEN>"
      }
    }
  }
}
```

### Codex (`~/.codex/config.toml`)
```toml
[mcp_servers.sace]
url = "http://127.0.0.1:8443/v1/repos/myrepo/mcp"
http_headers = { Authorization = "Bearer <YOUR_TOKEN>" }
```

### Stdio-Only MCP Clients (Compatibility Fallback)
```bash
SACE_TOKEN="<YOUR_TOKEN>" ~/.sace/bin/sace-server proxy \
  --url http://127.0.0.1:8443/v1/repos/myrepo/mcp
```
