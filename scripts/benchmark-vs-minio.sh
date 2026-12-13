#!/usr/bin/env bash
set -euo pipefail

# Reproducible resource-comparison benchmark: FerroS3 vs MinIO.
# Measures: Docker image size, binary size, cold start time, idle RAM,
# peak RAM under concurrent load, and total elapsed time for 100 PUT (64 KB)
# + 100 GET + 100 HEAD requests across 8 worker threads.

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
FERROS3_IMAGE="ferros3:bench"
MINIO_IMAGE="${MINIO_IMAGE:-minio/minio:latest}"
MINIO_FALLBACK_IMAGE="quay.io/minio/minio:latest"

ACCESS_KEY="benchaccesskey"
SECRET_KEY="benchsecretkey12345"
BUCKET="bench-bucket"
NUM_OBJECTS="${NUM_OBJECTS:-100}"
OBJ_SIZE_BYTES="${OBJ_SIZE_BYTES:-65536}" # 64 KB
WORKERS="${WORKERS:-8}"

FERROS3_PORT="${FERROS3_PORT:-18080}"
MINIO_PORT="${MINIO_PORT:-19000}"

TMPDIR_ROOT="$(mktemp -d)"
FERROS3_CONTAINER="ferros3-bench-$$"
MINIO_CONTAINER="minio-bench-$$"

cleanup() {
  docker rm -f "$FERROS3_CONTAINER" "$MINIO_CONTAINER" >/dev/null 2>&1 || true
  rm -rf "$TMPDIR_ROOT"
}
trap cleanup EXIT

echo "==> Building FerroS3 image ($FERROS3_IMAGE)..."
docker build -t "$FERROS3_IMAGE" "$REPO_ROOT"

echo "==> Pulling MinIO image ($MINIO_IMAGE)..."
if ! docker pull "$MINIO_IMAGE" >/dev/null 2>&1; then
  echo "    Fallback to $MINIO_FALLBACK_IMAGE..."
  MINIO_IMAGE="$MINIO_FALLBACK_IMAGE"
  docker pull "$MINIO_IMAGE" >/dev/null
fi

human_bytes() {
  python3 - "$1" <<'PY'
import sys
n = float(sys.argv[1])
for unit in ["B", "KB", "MB", "GB"]:
    if n < 1024 or unit == "GB":
        print(f"{n:.2f} {unit}" if unit != "B" else f"{int(n)} B")
        break
    n /= 1024.0
PY
}

image_size_bytes() {
  docker image inspect --format '{{.Size}}' "$1"
}

ferros3_bin_size_bytes() {
  local cid
  cid="$(docker create "$FERROS3_IMAGE")"
  docker cp "$cid:/app/ferros3" "$TMPDIR_ROOT/ferros3-bin"
  docker rm "$cid" >/dev/null
  wc -c < "$TMPDIR_ROOT/ferros3-bin" | tr -d ' '
}

minio_bin_size_bytes() {
  local cid
  cid="$(docker create "$MINIO_IMAGE")"
  if docker cp "$cid:/usr/bin/minio" "$TMPDIR_ROOT/minio-bin" 2>/dev/null; then
    docker rm "$cid" >/dev/null
    wc -c < "$TMPDIR_ROOT/minio-bin" | tr -d ' '
  else
    docker rm "$cid" >/dev/null
    echo "N/A"
  fi
}

wait_for_port_ms() {
  local port="$1"
  python3 - "$port" <<'PY'
import socket, sys, time
port = int(sys.argv[1])
start = time.monotonic()
deadline = start + 30.0
while time.monotonic() < deadline:
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=0.2):
            elapsed_ms = (time.monotonic() - start) * 1000.0
            print(f"{elapsed_ms:.0f}")
            sys.exit(0)
    except OSError:
        time.sleep(0.01)
sys.exit(1)
PY
}

mem_mib() {
  local container="$1"
  local raw
  raw="$(docker stats --no-stream --format '{{.MemUsage}}' "$container" 2>/dev/null | awk '{print $1}')"
  python3 - "$raw" <<'PY'
import re, sys
s = sys.argv[1].strip()
m = re.match(r'^([0-9.]+)\s*([KMG]?i?B)$', s, re.I)
if not m:
    print("0")
    sys.exit(0)
val = float(m.group(1))
unit = m.group(2).lower()
factors = {
    "b": 1 / (1024 * 1024),
    "kb": 1000 / (1024 * 1024),
    "kib": 1 / 1024,
    "mb": 1000 * 1000 / (1024 * 1024),
    "mib": 1.0,
    "gb": 1000 * 1000 * 1000 / (1024 * 1024),
    "gib": 1024.0,
}
print(f"{val * factors.get(unit, 1.0):.2f}")
PY
}

run_s3_load() {
  local port="$1"
  local container="$2"
  local is_minio="$3"
  local mem_log="$TMPDIR_ROOT/mem-${container}.log"
  : > "$mem_log"

  # Background memory sampler
  (
    while true; do
      mem_mib "$container" >> "$mem_log" 2>/dev/null || true
      sleep 0.25
    done
  ) &
  local sampler_pid=$!

  local elapsed_s
  elapsed_s="$(python3 - "$port" "$ACCESS_KEY" "$SECRET_KEY" "$BUCKET" "$NUM_OBJECTS" "$OBJ_SIZE_BYTES" "$WORKERS" "$is_minio" <<'PY'
import concurrent.futures
import datetime
import hashlib
import hmac
import http.client
import sys
import time

port = int(sys.argv[1])
access_key = sys.argv[2]
secret_key = sys.argv[3]
bucket = sys.argv[4]
num_objects = int(sys.argv[5])
obj_size = int(sys.argv[6])
workers = int(sys.argv[7])
create_bucket = sys.argv[8] == "1"
region = "us-east-1"
service = "s3"

def sign(key, msg):
    return hmac.new(key, msg.encode("utf-8"), hashlib.sha256).digest()

def signing_key(date_stamp):
    k_date = sign(("AWS4" + secret_key).encode("utf-8"), date_stamp)
    k_region = sign(k_date, region)
    k_service = sign(k_region, service)
    return sign(k_service, "aws4_request")

def s3_request(method, path, body=b""):
    now = datetime.datetime.now(datetime.timezone.utc)
    amz_date = now.strftime("%Y%m%dT%H%M%SZ")
    date_stamp = now.strftime("%Y%m%d")
    payload_hash = hashlib.sha256(body).hexdigest()
    host = f"127.0.0.1:{port}"
    canonical_headers = f"host:{host}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{amz_date}\n"
    signed_headers = "host;x-amz-content-sha256;x-amz-date"
    canonical_request = f"{method}\n{path}\n\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
    credential_scope = f"{date_stamp}/{region}/{service}/aws4_request"
    string_to_sign = (
        f"AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n"
        f"{hashlib.sha256(canonical_request.encode('utf-8')).hexdigest()}"
    )
    signature = hmac.new(
        signing_key(date_stamp), string_to_sign.encode("utf-8"), hashlib.sha256
    ).hexdigest()
    auth = (
        f"AWS4-HMAC-SHA256 Credential={access_key}/{credential_scope}, "
        f"SignedHeaders={signed_headers}, Signature={signature}"
    )
    headers = {
        "Host": host,
        "x-amz-date": amz_date,
        "x-amz-content-sha256": payload_hash,
        "Authorization": auth,
    }
    if body:
        headers["Content-Length"] = str(len(body))
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
    try:
        conn.request(method, path, body=body if body else None, headers=headers)
        resp = conn.getresponse()
        data = resp.read()
        return resp.status, data
    finally:
        conn.close()

if create_bucket:
    status, data = s3_request("PUT", f"/{bucket}")
    if status not in (200, 409):
        raise RuntimeError(f"Bucket create failed: {status} {data[:200]!r}")

payload = b"A" * obj_size

def put_obj(i):
    status, data = s3_request("PUT", f"/{bucket}/obj-{i}.bin", payload)
    if status not in (200, 201):
        raise RuntimeError(f"PUT obj-{i} failed: {status} {data[:200]!r}")

def get_obj(i):
    status, data = s3_request("GET", f"/{bucket}/obj-{i}.bin")
    if status != 200 or len(data) != obj_size:
        raise RuntimeError(f"GET obj-{i} failed: {status} len={len(data)}")

def head_obj(i):
    status, _ = s3_request("HEAD", f"/{bucket}/obj-{i}.bin")
    if status != 200:
        raise RuntimeError(f"HEAD obj-{i} failed: {status}")

t0 = time.monotonic()
with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as ex:
    list(ex.map(put_obj, range(num_objects)))
    list(ex.map(get_obj, range(num_objects)))
    list(ex.map(head_obj, range(num_objects)))
elapsed = time.monotonic() - t0
print(f"{elapsed:.2f}")
PY
)"

  kill "$sampler_pid" >/dev/null 2>&1 || true
  wait "$sampler_pid" >/dev/null 2>&1 || true

  local peak_mib
  peak_mib="$(sort -n "$mem_log" | tail -n 1)"
  if [ -z "$peak_mib" ]; then peak_mib="0.00"; fi
  echo "${elapsed_s}|${peak_mib}"
}

echo "==> Measuring FerroS3..."
FERROS3_DATA="$TMPDIR_ROOT/ferros3-data"
mkdir -p "$FERROS3_DATA"
cat > "$TMPDIR_ROOT/config.yaml" <<EOF
port: 8080
endpoint: "0.0.0.0"
verbose: false
cache_size: 10000
stat_cache_ttl_secs: 30
fsync: true
request_timeout_secs: 30
prune_empty_dirs: true
auth:
  access_key: "${ACCESS_KEY}"
  secret_key: "${SECRET_KEY}"
buckets:
  - name: "${BUCKET}"
    storage: "/data"
EOF

FERROS3_IMG_BYTES="$(image_size_bytes "$FERROS3_IMAGE")"
FERROS3_BIN_BYTES="$(ferros3_bin_size_bytes)"

docker run -d --name "$FERROS3_CONTAINER" \
  -p "${FERROS3_PORT}:8080" \
  -v "$TMPDIR_ROOT/config.yaml:/app/config.yaml:ro" \
  -v "$FERROS3_DATA:/data" \
  "$FERROS3_IMAGE" >/dev/null

FERROS3_START_MS="$(wait_for_port_ms "$FERROS3_PORT")"
sleep 5
FERROS3_IDLE_MIB="$(mem_mib "$FERROS3_CONTAINER")"
FERROS3_LOAD="$(run_s3_load "$FERROS3_PORT" "$FERROS3_CONTAINER" "0")"
FERROS3_ELAPSED_S="${FERROS3_LOAD%%|*}"
FERROS3_PEAK_MIB="${FERROS3_LOAD##*|}"
docker rm -f "$FERROS3_CONTAINER" >/dev/null

echo "==> Measuring MinIO ($MINIO_IMAGE)..."
MINIO_DATA="$TMPDIR_ROOT/minio-data"
mkdir -p "$MINIO_DATA"

MINIO_IMG_BYTES="$(image_size_bytes "$MINIO_IMAGE")"
MINIO_BIN_BYTES="$(minio_bin_size_bytes)"

docker run -d --name "$MINIO_CONTAINER" \
  -p "${MINIO_PORT}:9000" \
  -e "MINIO_ROOT_USER=${ACCESS_KEY}" \
  -e "MINIO_ROOT_PASSWORD=${SECRET_KEY}" \
  -v "$MINIO_DATA:/data" \
  "$MINIO_IMAGE" server /data >/dev/null

MINIO_START_MS="$(wait_for_port_ms "$MINIO_PORT")"
sleep 5
MINIO_IDLE_MIB="$(mem_mib "$MINIO_CONTAINER")"
MINIO_LOAD="$(run_s3_load "$MINIO_PORT" "$MINIO_CONTAINER" "1")"
MINIO_ELAPSED_S="${MINIO_LOAD%%|*}"
MINIO_PEAK_MIB="${MINIO_LOAD##*|}"
MINIO_VERSION="$(docker inspect --format '{{.Config.Labels.version}}' "$MINIO_IMAGE" 2>/dev/null || true)"
docker rm -f "$MINIO_CONTAINER" >/dev/null

FERROS3_IMG_H="$(human_bytes "$FERROS3_IMG_BYTES")"
MINIO_IMG_H="$(human_bytes "$MINIO_IMG_BYTES")"
FERROS3_BIN_H="$(human_bytes "$FERROS3_BIN_BYTES")"
if [ "$MINIO_BIN_BYTES" = "N/A" ]; then
  MINIO_BIN_H="N/A"
else
  MINIO_BIN_H="$(human_bytes "$MINIO_BIN_BYTES")"
fi

HOST_ARCH="$(uname -m)"
HOST_OS="$(uname -s)"
DOCKER_VER="$(docker version --format '{{.Server.Version}}' 2>/dev/null || echo unknown)"

cat <<EOF

## Benchmark Results

| Metric | FerroS3 | MinIO |
| :--- | :---: | :---: |
| **Docker Image Size** | ${FERROS3_IMG_H} | ${MINIO_IMG_H} |
| **Binary Size** | ${FERROS3_BIN_H} | ${MINIO_BIN_H} |
| **Cold Start Time (TCP ready)** | ${FERROS3_START_MS} ms | ${MINIO_START_MS} ms |
| **Idle Memory (after 5s)** | ${FERROS3_IDLE_MIB} MiB | ${MINIO_IDLE_MIB} MiB |
| **Peak Memory Under Load** | ${FERROS3_PEAK_MIB} MiB | ${MINIO_PEAK_MIB} MiB |
| **Workload Duration (${NUM_OBJECTS} PUT 64KB + ${NUM_OBJECTS} GET + ${NUM_OBJECTS} HEAD, ${WORKERS} threads)** | ${FERROS3_ELAPSED_S} s | ${MINIO_ELAPSED_S} s |

Environment:
- Host: ${HOST_OS} (${HOST_ARCH})
- Docker Engine: ${DOCKER_VER}
- MinIO Image: ${MINIO_IMAGE} (version: ${MINIO_VERSION:-unknown})
- FerroS3 Image: ${FERROS3_IMAGE} (multi-stage static musl on \`scratch\`)
EOF
