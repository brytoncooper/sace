# Self-Hosted S3 for the SACE Blob Store

`sace-server` stores binary and large files in a content-addressed blob store (Issue #177). The default `LocalBlobStore` needs no extra service. This directory runs an S3-compatible backend for `--blob-store s3` when you want blobs off the server's disk, shared between servers, or kept in object storage.

Architecture, upload API, and the full configuration reference: [docs/BLOB_STORAGE.md](../../docs/BLOB_STORAGE.md).

> **No MinIO.** MinIO no longer publishes open-source Docker images. This setup uses [RustFS](https://github.com/rustfs/rustfs) (`rustfs/rustfs:latest`, Apache-2.0, multi-arch `linux/amd64` + `linux/arm64`) and documents [SeaweedFS](https://github.com/seaweedfs/seaweedfs), AWS S3, and Cloudflare R2 as alternatives.

## Quickstart: RustFS (recommended)

1. Pick credentials and start RustFS. Both ports bind to `127.0.0.1` only:

   ```bash
   export SACE_S3_ACCESS_KEY=saceadmin
   export SACE_S3_SECRET_KEY="$(openssl rand -base64 32)"
   docker compose -f deploy/s3/docker-compose.yml up -d
   docker compose -f deploy/s3/docker-compose.yml ps
   ```

   | Endpoint | Default | Override |
   |---|---|---|
   | S3 API | `http://127.0.0.1:9100` | `SACE_S3_PORT` |
   | Web console | `http://127.0.0.1:9101` | `SACE_S3_CONSOLE_PORT` |
   | Browser CORS origins | `http://127.0.0.1:8443,http://localhost:8443` | `SACE_S3_CORS_ORIGINS` |

   Data lives in the named Docker volume `sace-s3_rustfs-data` and survives `docker compose down` (only `down -v` deletes it).

2. Start `sace-server` against it. Keep the same two variables exported in this shell: `sace-server` reads `SACE_S3_ACCESS_KEY` / `SACE_S3_SECRET_KEY` from the environment, which keeps them out of `ps` output and shell history (`--s3-access-key` / `--s3-secret-key` also exist, but avoid them outside throwaway setups).

   ```bash
   sace-server serve \
     --blob-store s3 \
     --s3-endpoint http://127.0.0.1:9100 \
     --s3-bucket sace-blobs \
     --s3-create-bucket
   ```

   `--s3-create-bucket` creates `sace-blobs` on first start if it does not exist. Add your usual `serve` flags (`--bind`, `--data-dir`, TLS) as before.

3. Check the backend:

   ```bash
   curl -fsS -H "Authorization: Bearer <token>" http://127.0.0.1:8443/v1/blobs/status
   ```

Stop RustFS with `docker compose -f deploy/s3/docker-compose.yml down`.

## Alternative: SeaweedFS

[SeaweedFS](https://github.com/seaweedfs/seaweedfs) (`chrislusf/seaweedfs:latest`, Apache-2.0) also serves an S3 gateway. Save this as `deploy/s3/seaweedfs-s3.json` with your own keys:

```json
{
  "identities": [
    {
      "name": "sace",
      "credentials": [
        { "accessKey": "saceadmin", "secretKey": "change-me-in-production" }
      ],
      "actions": ["Admin", "Read", "Write", "List", "Tagging"]
    }
  ]
}
```

and this as `deploy/s3/docker-compose.seaweedfs.yml`:

```yaml
name: sace-s3-seaweedfs

services:
  seaweedfs:
    image: chrislusf/seaweedfs:latest
    restart: unless-stopped
    command: server -dir=/data -s3 -s3.port=8333 -s3.config=/etc/seaweedfs/s3.json
    ports:
      - "127.0.0.1:${SACE_S3_PORT:-9100}:8333"
    volumes:
      - seaweedfs-data:/data
      - ./seaweedfs-s3.json:/etc/seaweedfs/s3.json:ro

volumes:
  seaweedfs-data:
```

Then run `docker compose -f deploy/s3/docker-compose.seaweedfs.yml up -d` and start `sace-server` exactly as in the RustFS quickstart, with `SACE_S3_ACCESS_KEY` / `SACE_S3_SECRET_KEY` set to the keys in `seaweedfs-s3.json`. Run only one of RustFS or SeaweedFS on a given `SACE_S3_PORT`.

## Managed: AWS S3 and Cloudflare R2

No container is needed. Create the bucket ahead of time and omit `--s3-create-bucket`, so the server's credentials never need bucket-creation rights.

**AWS S3**

```bash
export SACE_S3_ACCESS_KEY=AKIA...
export SACE_S3_SECRET_KEY=...
sace-server serve \
  --blob-store s3 \
  --s3-endpoint https://s3.us-east-1.amazonaws.com \
  --s3-region us-east-1 \
  --s3-bucket my-sace-blobs
```

Use the regional endpoint and `--s3-region` (`SACE_S3_REGION`) of the bucket's region; the default region is `us-east-1`. Grant the IAM user only `s3:ListBucket` on the bucket and `s3:GetObject`, `s3:PutObject`, `s3:DeleteObject`, `s3:AbortMultipartUpload`, `s3:ListMultipartUploadParts` on `arn:aws:s3:::my-sace-blobs/*`. Add an S3 lifecycle rule that aborts incomplete multipart uploads after a day or so to reclaim parts from interrupted uploads.

**Cloudflare R2**

```bash
export SACE_S3_ACCESS_KEY=<r2-access-key-id>
export SACE_S3_SECRET_KEY=<r2-secret-access-key>
sace-server serve \
  --blob-store s3 \
  --s3-endpoint https://<ACCOUNT_ID>.r2.cloudflarestorage.com \
  --s3-region auto \
  --s3-bucket sace-blobs
```

Create the bucket in the Cloudflare dashboard (or `wrangler r2 bucket create sace-blobs`) and an R2 API token scoped to *Object Read & Write* on that bucket only. R2 expects SigV4 requests signed with the region `auto`, hence `--s3-region auto`.

For an `https://` endpoint behind a private CA, set `SACE_S3_CA_PEM` to the path of its PEM CA bundle (it replaces the system roots). Other knobs (`--s3-prefix`, `--s3-public-endpoint`, `--blob-dir`) are listed in [docs/BLOB_STORAGE.md](../../docs/BLOB_STORAGE.md#sace-server-serve-flags).

## Security

- **Keep S3 private.** The compose file binds the S3 API and console to `127.0.0.1`. To reach it from other machines, publish it only on a private interface (a Tailscale `100.x` address or a LAN address behind your firewall), never `0.0.0.0` on a public host.
- **Rotate the defaults first.** `saceadmin` / `change-me-in-production` are placeholders. Set strong `SACE_S3_ACCESS_KEY` / `SACE_S3_SECRET_KEY` before the service is reachable by anything but you. RustFS reads credentials at start, so rotate with `docker compose ... up -d` after changing them, then restart `sace-server` with the same values.
- **Keep secrets out of argv and Git.** Pass credentials through the environment (or an env file with mode `0600`), not as command-line flags, and never commit them. `serve` records its argv and environment in `<data-dir>/serve.json` (mode `0600`) so `sace-server upgrade` can restart it, so protect the data directory too.
- **Use TLS off-box.** Plain `http://` is fine on loopback. Across a network, use Tailscale (already encrypted) or put TLS in front of the S3 endpoint.
- **Narrow CORS.** `SACE_S3_CORS_ORIGINS` should list only the origins that serve the SACE dashboard.
