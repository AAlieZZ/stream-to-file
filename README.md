# example-stream-to-file (Basic Auth + Optional Subdirectory)

Minimal modification of `axum/examples/stream-to-file` adding:
1. **HTTP Basic Auth** middleware (`UPLOAD_USER` / `UPLOAD_PASS`, defaults: `admin` / `changeme`) with constant-time comparison and `WWW-Authenticate: Basic realm="Upload"`.
2. **Optional save subdirectory** (`dir` query parameter or multipart form field), validated against path traversal (`..`, `.`, leading `/`, `\`).

## Quick Start (Prebuilt Release Binary)

Target: `stable-x86_64-unknown-linux-gnu` (`rustc 1.101.0`)

```bash
chmod +x bin/example-stream-to-file
UPLOAD_USER=admin UPLOAD_PASS=your_password ./bin/example-stream-to-file
```

### Upload Examples

```bash
# 1. Raw body upload to default uploads/
curl -u admin:your_password -X POST --data-binary @local.txt http://127.0.0.1:3000/file/local.txt

# 2. Raw body upload to uploads/2026/logs/local.txt
curl -u admin:your_password -X POST --data-binary @local.txt "http://127.0.0.1:3000/file/local.txt?dir=2026/logs"

# 3. Multipart upload with optional subdirectory
curl -u admin:your_password -F "dir=photos/2026" -F "file=@local.txt" http://127.0.0.1:3000/
```

## Build & Test from Source

```bash
cargo test
cargo build --release --target x86_64-unknown-linux-gnu
```
