#!/usr/bin/env bash
# Offline regression suite for scripts/publish-mac-update.sh.
# Uses runtime-generated Node Ed25519 keys, independent Sparkle 2.10.1 signature
# verification, PATH-based Apple/SSH stubs, and ephemeral loopback HTTP origins.
# Runs identically on Linux and macOS without real Apple tools, keys, or network.
set -euo pipefail
unset CDPATH

repo_root=$(cd "$(dirname "$0")/.." && pwd)

REAL_NODE=$(command -v node)
REAL_CURL=$(command -v curl)
REAL_CP=$(command -v cp)
REAL_MKDIR=$(command -v mkdir)
REAL_CHMOD=$(command -v chmod)
REAL_DIRNAME=$(command -v dirname)
REAL_BASENAME=$(command -v basename)
REAL_MKTEMP=$(command -v mktemp)
REAL_BASH=$(command -v bash)
REAL_SH=$(command -v sh)
REAL_READLINK=$(command -v readlink)
REAL_TR=$(command -v tr)
REAL_CAT=$(command -v cat)
REAL_RM=$(command -v rm)
REAL_MV=$(command -v mv)
REAL_LN=$(command -v ln)
REAL_TAR=$(command -v tar)
REAL_WC=$(command -v wc)
REAL_BASE64=$(command -v base64)
REAL_DATE=$(command -v date)
REAL_SLEEP=$(command -v sleep)
REAL_HOSTNAME=$(command -v hostname)
REAL_HEAD=$(command -v head)
REAL_SHASUM=$(command -v shasum || true)
REAL_SHA256SUM=$(command -v sha256sum || true)

if [ -z "$REAL_SHASUM" ] && [ -z "$REAL_SHA256SUM" ]; then
  echo "test-mac-updates: need shasum or sha256sum on PATH" >&2
  exit 1
fi

tmp_base=${TMPDIR:-/tmp}
tmp_base=${tmp_base%/}
work_root=$(mktemp -d "${tmp_base}/voice-agent-mac-updates-test.XXXXXX")
SERVER_PIDS=()

cleanup_all() {
  local pid=""
  if [ "${#SERVER_PIDS[@]}" -gt 0 ]; then
    for pid in "${SERVER_PIDS[@]}"; do
      if [ -n "$pid" ]; then
        kill "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
      fi
    done
  fi
  "$REAL_RM" -rf "$work_root" || true
}
trap cleanup_all EXIT

pass_count=0
fail_count=0

fail_case() {
  echo "test-mac-updates: FAIL: $1" >&2
  if [ $# -ge 2 ]; then
    echo "  detail: $2" >&2
  fi
  fail_count=$((fail_count + 1))
}

pass_case() {
  echo "test-mac-updates: ok: $1" >&2
  pass_count=$((pass_count + 1))
}

sha256_file() {
  local out=""
  if [ -n "$REAL_SHASUM" ]; then
    out=$("$REAL_SHASUM" -a 256 "$1")
  else
    out=$("$REAL_SHA256SUM" "$1")
  fi
  printf '%s' "${out%%[ 	]*}" | "$REAL_TR" 'ABCDEF' 'abcdef'
}

# =============================================================================
# Helper Node scripts (runtime keygen, loopback HTTP server, independent verifier)
# =============================================================================
KEYGEN_JS="$work_root/keygen.js"
"$REAL_CAT" > "$KEYGEN_JS" <<'JS'
"use strict";
const fs = require("fs");
const crypto = require("crypto");
const [seedOutPath, pubOutPath, pemOutPath] = process.argv.slice(2);
const { privateKey, publicKey } = crypto.generateKeyPairSync("ed25519");
const pkcs8 = privateKey.export({ format: "der", type: "pkcs8" });
const spki = publicKey.export({ format: "der", type: "spki" });
const seed = pkcs8.subarray(pkcs8.length - 32);
const pubRaw = spki.subarray(spki.length - 32);
fs.writeFileSync(seedOutPath, seed.toString("base64") + "\n", { mode: 0o600 });
fs.writeFileSync(pubOutPath, pubRaw.toString("base64") + "\n", { mode: 0o644 });
if (pemOutPath) {
  fs.writeFileSync(pemOutPath, privateKey.export({ format: "pem", type: "pkcs8" }), { mode: 0o600 });
}
JS

SERVER_JS="$work_root/origin-server.js"
"$REAL_CAT" > "$SERVER_JS" <<'JS'
"use strict";
const fs = require("fs");
const path = require("path");
const http = require("http");

const [rootDir, portFile, corruptCtrlFile, parentPidStr] = process.argv.slice(2);
const resolvedRoot = path.resolve(rootDir);
const parentPid = Number(parentPidStr);

// Watchdog so the loopback server cannot outlive its test runner parent.
const watchdog = setInterval(() => {
  try {
    process.kill(parentPid, 0);
  } catch {
    process.exit(0);
  }
}, 500);
watchdog.unref();

const server = http.createServer((req, res) => {
  if (req.method !== "GET" && req.method !== "HEAD") {
    res.writeHead(405);
    res.end("method not allowed");
    return;
  }
  const urlObj = new URL(req.url, "http://127.0.0.1");
  const reqPath = decodeURIComponent(urlObj.pathname);
  const rel = reqPath.replace(/^\/+/, "");
  const fullPath = path.resolve(resolvedRoot, rel);
  if (!fullPath.startsWith(resolvedRoot + path.sep) && fullPath !== resolvedRoot) {
    res.writeHead(403);
    res.end("forbidden");
    return;
  }
  if (!fs.existsSync(fullPath) || !fs.statSync(fullPath).isFile()) {
    res.writeHead(404);
    res.end("not found");
    return;
  }
  let body = Buffer.from(fs.readFileSync(fullPath));
  if (corruptCtrlFile && fs.existsSync(corruptCtrlFile)) {
    try {
      const ctrl = JSON.parse(fs.readFileSync(corruptCtrlFile, "utf8"));
      if (ctrl && ctrl.corruptPath && reqPath === ctrl.corruptPath && body.length > 0) {
        const idx = Math.min(Math.floor(body.length / 2), body.length - 1);
        body[idx] = body[idx] ^ 0xff;
      }
    } catch {
      // ignore malformed control file
    }
  }
  const isFeed = reqPath.endsWith("/appcast.xml") || reqPath.endsWith("/candidate-appcast.xml");
  const isRelease = reqPath.includes("/releases/");
  const headers = {
    "Content-Length": String(body.length),
    "Content-Type": isFeed ? "application/xml; charset=utf-8" : "application/octet-stream",
  };
  if (isFeed) {
    headers["Cache-Control"] = "no-cache";
  } else if (isRelease) {
    headers["Cache-Control"] = "public, max-age=31536000, immutable";
  }
  res.writeHead(200, headers);
  if (req.method === "HEAD") {
    res.end();
  } else {
    res.end(body);
  }
});

server.listen(0, "127.0.0.1", () => {
  const addr = server.address();
  fs.writeFileSync(portFile, String(addr.port) + "\n", "utf8");
});
JS

# Completely independent Sparkle 2.10.1 feed + enclosure cryptographic verifier.
INDEP_VERIFY_JS="$work_root/independent-verify.js"
"$REAL_CAT" > "$INDEP_VERIFY_JS" <<'JS'
"use strict";
const http = require("http");
const crypto = require("crypto");

const SPKI_PREFIX = Buffer.from("302a300506032b6570032100", "hex");

function pubKeyFromB64(b64) {
  const raw = Buffer.from(b64.trim(), "base64");
  if (raw.length !== 32) throw new Error(`expected 32-byte public key, got ${raw.length}`);
  return crypto.createPublicKey({ key: Buffer.concat([SPKI_PREFIX, raw]), format: "der", type: "spki" });
}

function httpGet(url) {
  return new Promise((resolve, reject) => {
    http
      .get(url, (res) => {
        const chunks = [];
        res.on("data", (c) => chunks.push(c));
        res.on("end", () => resolve({ status: res.statusCode, headers: res.headers, body: Buffer.concat(chunks) }));
      })
      .on("error", reject);
  });
}

function extractSparkleSignedAppcast(buf) {
  const prefix = Buffer.from("<!-- sparkle-signatures:\n", "utf8");
  const suffix = Buffer.from("-->", "utf8");
  const idx = buf.lastIndexOf(prefix);
  if (idx === -1) throw new Error("missing Sparkle 2.10.1 signature comment");
  const content = buf.subarray(0, idx);
  const endIdx = buf.indexOf(suffix, idx + prefix.length);
  if (endIdx === -1) throw new Error("unterminated Sparkle signature comment");
  const block = buf.subarray(idx + prefix.length, endIdx).toString("utf8");
  let edSignature = null;
  let length = null;
  for (const line of block.split(/\r?\n/)) {
    if (line.startsWith("edSignature:")) edSignature = line.slice("edSignature:".length).trim();
    if (line.startsWith("length:")) length = Number(line.slice("length:".length).trim());
  }
  if (!edSignature || !Number.isFinite(length)) {
    throw new Error("signature comment missing edSignature or length");
  }
  return { content, edSignature, length };
}

function parseItems(xmlStr) {
  const items = [];
  const re = /<item>([\s\S]*?)<\/item>/g;
  let m;
  while ((m = re.exec(xmlStr)) !== null) {
    const b = m[1];
    const get = (t) => {
      const r = b.match(new RegExp(`<${t}>([\\s\\S]*?)</${t}>`));
      return r ? r[1].trim() : null;
    };
    const enc = b.match(/<enclosure\b([^>]*?)\/?>/);
    if (!enc) throw new Error("missing enclosure");
    const attrs = {};
    const are = /([A-Za-z0-9:_-]+)="([^"]*)"/g;
    let am;
    while ((am = are.exec(enc[1])) !== null) attrs[am[1]] = am[2];
    items.push({
      version: get("sparkle:shortVersionString"),
      build: Number(get("sparkle:version")),
      minMacos: get("sparkle:minimumSystemVersion"),
      enclosureUrl: attrs.url,
      length: Number(attrs.length),
      edSignature: attrs["sparkle:edSignature"],
    });
  }
  return items;
}

(async () => {
  const [feedUrl, pubB64, wrongPubB64, expectedVersion, expectedBuildStr, expectedChannel, saveArchivePath] =
    process.argv.slice(2);
  const pubKey = pubKeyFromB64(pubB64);
  const wrongKey = wrongPubB64 ? pubKeyFromB64(wrongPubB64) : null;

  const feedResp = await httpGet(feedUrl);
  if (feedResp.status !== 200) throw new Error(`feed GET ${feedUrl} returned ${feedResp.status}`);
  if (feedResp.headers["cache-control"] !== "no-cache") {
    throw new Error(`expected Cache-Control: no-cache on feed, got ${feedResp.headers["cache-control"]}`);
  }
  const { content, edSignature, length } = extractSparkleSignedAppcast(feedResp.body);
  if (length !== content.length) {
    throw new Error(`feed length mismatch: declared ${length}, actual ${content.length}`);
  }
  const feedSigBuf = Buffer.from(edSignature, "base64");
  if (feedSigBuf.length !== 64) throw new Error("feed edSignature must be 64 bytes");
  if (!crypto.verify(null, content, pubKey, feedSigBuf)) {
    throw new Error("independent Ed25519 verification of appcast feed FAILED");
  }
  if (wrongKey && crypto.verify(null, content, wrongKey, feedSigBuf)) {
    throw new Error("wrong channel key unexpectedly verified appcast feed");
  }

  const items = parseItems(content.toString("utf8"));
  if (items.length === 0) throw new Error("no items in appcast");
  const head = items[0];
  if (expectedVersion && head.version !== expectedVersion) {
    throw new Error(`expected head version ${expectedVersion}, got ${head.version}`);
  }
  if (expectedBuildStr && head.build !== Number(expectedBuildStr)) {
    throw new Error(`expected head build ${expectedBuildStr}, got ${head.build}`);
  }
  if (expectedChannel) {
    const wantPath = `/${expectedChannel}/releases/${head.version}-b${head.build}/`;
    if (!head.enclosureUrl.includes(wantPath)) {
      throw new Error(`enclosure URL ${head.enclosureUrl} does not include ${wantPath}`);
    }
  }

  const archResp = await httpGet(head.enclosureUrl);
  if (archResp.status !== 200) throw new Error(`archive GET ${head.enclosureUrl} returned ${archResp.status}`);
  if (archResp.headers["cache-control"] !== "public, max-age=31536000, immutable") {
    throw new Error(`expected immutable cache header on archive, got ${archResp.headers["cache-control"]}`);
  }
  if (archResp.body.length !== head.length) {
    throw new Error(`archive length mismatch: enclosure ${head.length}, served ${archResp.body.length}`);
  }
  const encSigBuf = Buffer.from(head.edSignature, "base64");
  if (encSigBuf.length !== 64) throw new Error("enclosure edSignature must be 64 bytes");
  if (!crypto.verify(null, archResp.body, pubKey, encSigBuf)) {
    throw new Error("independent Ed25519 verification of archive enclosure FAILED");
  }
  if (wrongKey && crypto.verify(null, archResp.body, wrongKey, encSigBuf)) {
    throw new Error("wrong channel key unexpectedly verified archive enclosure");
  }

  if (saveArchivePath) {
    require("fs").writeFileSync(saveArchivePath, archResp.body);
  }
  process.stdout.write(
    JSON.stringify({
      head,
      itemCount: items.length,
      archiveSha256: crypto.createHash("sha256").update(archResp.body).digest("hex"),
      feedSha256: crypto.createHash("sha256").update(feedResp.body).digest("hex"),
    }) + "\n"
  );
})().catch((err) => {
  process.stderr.write(`independent-verify error: ${err.message}\n`);
  process.exit(1);
});
JS

# =============================================================================
# Case setup helpers
# =============================================================================
start_origin_server() {
  local root_dir=$1
  local port_file=$2
  local corrupt_file=$3
  "$REAL_RM" -f "$port_file" "$corrupt_file"
  "$REAL_MKDIR" -p "$root_dir"
  "$REAL_NODE" "$SERVER_JS" "$root_dir" "$port_file" "$corrupt_file" "$$" &
  local spid=$!
  SERVER_PIDS[${#SERVER_PIDS[@]}]=$spid
  local tries=0
  while [ ! -s "$port_file" ]; do
    tries=$((tries + 1))
    if [ "$tries" -gt 100 ]; then
      echo "test-mac-updates: loopback server failed to start" >&2
      exit 1
    fi
    "$REAL_SLEEP" 0.05
  done
  STARTED_PORT=$("$REAL_CAT" "$port_file" | "$REAL_TR" -d '\r\n')
}

setup_case() {
  local case_id=$1
  CASE_DIR="$work_root/$case_id"
  "$REAL_RM" -rf "$CASE_DIR"
  "$REAL_MKDIR" -p \
    "$CASE_DIR/repo/scripts" \
    "$CASE_DIR/repo/apps/desktop/src-tauri" \
    "$CASE_DIR/home" \
    "$CASE_DIR/tmp" \
    "$CASE_DIR/bin" \
    "$CASE_DIR/keys" \
    "$CASE_DIR/origin" \
    "$CASE_DIR/bundles"

  "$REAL_CP" "$repo_root/scripts/publish-mac-update.sh" "$CASE_DIR/repo/scripts/publish-mac-update.sh"
  "$REAL_CP" "$repo_root/apps/desktop/src-tauri/tauri.conf.json" "$CASE_DIR/repo/apps/desktop/src-tauri/tauri.conf.json"
  "$REAL_CHMOD" +x "$CASE_DIR/repo/scripts/publish-mac-update.sh"

  STUB_LOG="$CASE_DIR/calls.log"
  : > "$STUB_LOG"

  # Generate fresh independent Ed25519 keypairs for stable and other at runtime.
  "$REAL_NODE" "$KEYGEN_JS" "$CASE_DIR/keys/stable.seed" "$CASE_DIR/keys/stable.pub" "$CASE_DIR/keys/stable.pem"
  "$REAL_NODE" "$KEYGEN_JS" "$CASE_DIR/keys/other.seed" "$CASE_DIR/keys/other.pub"
  STABLE_PRIV="$CASE_DIR/keys/stable.seed"
  STABLE_PEM="$CASE_DIR/keys/stable.pem"
  STABLE_PUB=$("$REAL_CAT" "$CASE_DIR/keys/stable.pub" | "$REAL_TR" -d '\r\n')
  OTHER_PRIV="$CASE_DIR/keys/other.seed"
  OTHER_PUB=$("$REAL_CAT" "$CASE_DIR/keys/other.pub" | "$REAL_TR" -d '\r\n')

  # Link minimal real utilities into isolated bin.
  "$REAL_LN" -s "$REAL_NODE" "$CASE_DIR/bin/node"
  "$REAL_LN" -s "$REAL_CURL" "$CASE_DIR/bin/curl"
  "$REAL_LN" -s "$REAL_CP" "$CASE_DIR/bin/cp"
  "$REAL_LN" -s "$REAL_MKDIR" "$CASE_DIR/bin/mkdir"
  "$REAL_LN" -s "$REAL_CHMOD" "$CASE_DIR/bin/chmod"
  "$REAL_LN" -s "$REAL_DIRNAME" "$CASE_DIR/bin/dirname"
  "$REAL_LN" -s "$REAL_BASENAME" "$CASE_DIR/bin/basename"
  "$REAL_LN" -s "$REAL_MKTEMP" "$CASE_DIR/bin/mktemp"
  "$REAL_LN" -s "$REAL_BASH" "$CASE_DIR/bin/bash"
  "$REAL_LN" -s "$REAL_SH" "$CASE_DIR/bin/sh"
  "$REAL_LN" -s "$REAL_READLINK" "$CASE_DIR/bin/readlink"
  "$REAL_LN" -s "$REAL_TR" "$CASE_DIR/bin/tr"
  "$REAL_LN" -s "$REAL_CAT" "$CASE_DIR/bin/cat"
  "$REAL_LN" -s "$REAL_RM" "$CASE_DIR/bin/rm"
  "$REAL_LN" -s "$REAL_MV" "$CASE_DIR/bin/mv"
  "$REAL_LN" -s "$REAL_LN" "$CASE_DIR/bin/ln"
  "$REAL_LN" -s "$REAL_TAR" "$CASE_DIR/bin/tar"
  "$REAL_LN" -s "$REAL_WC" "$CASE_DIR/bin/wc"
  "$REAL_LN" -s "$REAL_BASE64" "$CASE_DIR/bin/base64"
  "$REAL_LN" -s "$REAL_DATE" "$CASE_DIR/bin/date"
  "$REAL_LN" -s "$REAL_SLEEP" "$CASE_DIR/bin/sleep"
  "$REAL_LN" -s "$REAL_HOSTNAME" "$CASE_DIR/bin/hostname"
  "$REAL_LN" -s "$REAL_HEAD" "$CASE_DIR/bin/head"
  if [ -n "$REAL_SHASUM" ]; then
    "$REAL_LN" -s "$REAL_SHASUM" "$CASE_DIR/bin/shasum"
  fi
  if [ -n "$REAL_SHA256SUM" ]; then
    "$REAL_LN" -s "$REAL_SHA256SUM" "$CASE_DIR/bin/sha256sum"
  fi

  "$REAL_CAT" > "$CASE_DIR/stub-lib.sh" <<'EOF'
#!/usr/bin/env bash
stub_log() {
  local out=""
  local first=1
  local arg=""
  for arg in "$@"; do
    if [ "$first" -eq 0 ]; then
      out="${out}<SEP>"
    fi
    out="${out}${arg}"
    first=0
  done
  printf '%s\n' "$out" >> "$STUB_LOG"
}
EOF

  # Stub: plutil (-convert xml1 -o - -- <plist>)
  "$REAL_CAT" > "$CASE_DIR/bin/plutil" <<EOF
#!$REAL_BASH
set -euo pipefail
. "$CASE_DIR/stub-lib.sh"
stub_log plutil "\$@"
if [ "\${1:-}" = "-convert" ] && [ "\${2:-}" = "xml1" ] && [ "\${3:-}" = "-o" ] && [ "\${4:-}" = "-" ] && [ "\${5:-}" = "--" ] && [ \$# -eq 6 ]; then
  exec "$REAL_CAT" "\$6"
fi
echo "unexpected plutil args: \$*" >&2
exit 98
EOF

  # Stub: codesign (--verify / --display)
  "$REAL_CAT" > "$CASE_DIR/bin/codesign" <<EOF
#!$REAL_BASH
set -euo pipefail
. "$CASE_DIR/stub-lib.sh"
stub_log codesign "\$@"
case "\${1:-}" in
  --verify)
    if [ "\${STUB_CODESIGN_VERIFY_EXIT:-0}" != "0" ]; then
      exit "\$STUB_CODESIGN_VERIFY_EXIT"
    fi
    exit 0
    ;;
  --display)
    if [ "\${STUB_CODESIGN_DISPLAY_EXIT:-0}" != "0" ]; then
      exit "\$STUB_CODESIGN_DISPLAY_EXIT"
    fi
    target=""
    for a in "\$@"; do target=\$a; done
    team_id="\${STUB_TEAM_ID:-ABCDE12345}"
    if [ -f "\$target/Contents/.stub-team-id" ]; then
      team_id=\$("$REAL_CAT" "\$target/Contents/.stub-team-id")
    fi
    ident="\${STUB_BUNDLE_ID:-com.jasonweddington.voice-agent}"
    if [ -f "\$target/Contents/.stub-bundle-id" ]; then
      ident=\$("$REAL_CAT" "\$target/Contents/.stub-bundle-id")
    fi
    {
      echo "Executable=\$target/Contents/MacOS/voice-agent-app"
      echo "Identifier=\$ident"
      echo "Format=app bundle with Mach-O thin (arm64)"
      echo "CodeDirectory v=20500 size=1000 flags=\${STUB_CODESIGN_FLAGS:-0x10000(runtime)} hashes=10+2 location=embedded"
      echo "Authority=\${STUB_CODESIGN_AUTHORITY:-Developer ID Application: Example Corp (\$team_id)}"
      echo "Authority=Developer ID Certification Authority"
      echo "Authority=Apple Root CA"
      echo "Timestamp=\${STUB_CODESIGN_TIMESTAMP:-Dec 13, 2026 at 12:00:00 PM}"
      echo "TeamIdentifier=\$team_id"
    } >&2
    exit 0
    ;;
  *)
    echo "unexpected codesign args: \$*" >&2
    exit 98
    ;;
esac
EOF

  # Stub: xcrun (stapler validate)
  "$REAL_CAT" > "$CASE_DIR/bin/xcrun" <<EOF
#!$REAL_BASH
set -euo pipefail
. "$CASE_DIR/stub-lib.sh"
stub_log xcrun "\$@"
if [ "\${1:-}" = "stapler" ] && [ "\${2:-}" = "validate" ]; then
  exit "\${STUB_STAPLER_EXIT:-0}"
fi
echo "unexpected xcrun args: \$*" >&2
exit 98
EOF

  # Stub: spctl (--assess)
  "$REAL_CAT" > "$CASE_DIR/bin/spctl" <<EOF
#!$REAL_BASH
set -euo pipefail
. "$CASE_DIR/stub-lib.sh"
stub_log spctl "\$@"
exit "\${STUB_SPCTL_EXIT:-0}"
EOF

  # Stub: lipo (-archs <file>)
  "$REAL_CAT" > "$CASE_DIR/bin/lipo" <<EOF
#!$REAL_BASH
set -euo pipefail
. "$CASE_DIR/stub-lib.sh"
stub_log lipo "\$@"
if [ "\${1:-}" = "-archs" ] && [ \$# -eq 2 ]; then
  if [ -f "\$2.arch" ]; then
    "$REAL_CAT" "\$2.arch"
  else
    printf '%s\n' "\${STUB_LIPO_ARCHS:-arm64}"
  fi
  exit 0
fi
echo "unexpected lipo args: \$*" >&2
exit 98
EOF

  # Stub: ditto (-c -k --keepParent / -x -k)
  "$REAL_CAT" > "$CASE_DIR/bin/ditto" <<EOF
#!$REAL_BASH
set -euo pipefail
. "$CASE_DIR/stub-lib.sh"
stub_log ditto "\$@"
if [ "\${1:-}" = "-c" ] && [ "\${2:-}" = "-k" ] && [ "\${3:-}" = "--keepParent" ]; then
  src=\$4
  dst=\$5
  "$REAL_TAR" -C "\$("$REAL_DIRNAME" "\$src")" -cf "\$dst" "\$("$REAL_BASENAME" "\$src")"
  exit 0
elif [ "\${1:-}" = "-x" ] && [ "\${2:-}" = "-k" ]; then
  src=\$3
  dst=\$4
  "$REAL_TAR" -C "\$dst" -xf "\$src"
  exit 0
fi
echo "unexpected ditto args: \$*" >&2
exit 98
EOF

  # Stub: ssh (executes the exact same POSIX sh origin transaction locally across the ssh CLI boundary)
  "$REAL_CAT" > "$CASE_DIR/bin/ssh" <<EOF
#!$REAL_BASH
set -euo pipefail
. "$CASE_DIR/stub-lib.sh"
stub_log ssh "\$@"
while [ \$# -gt 0 ]; do
  case "\$1" in
    -o|-p) shift 2 ;;
    -T) shift ;;
    --) shift; break ;;
    -*) shift ;;
    *) break ;;
  esac
done
if [ \$# -lt 2 ]; then
  echo "ssh stub: missing target or remote command" >&2
  exit 98
fi
target=\$1
remote_cmd=\$2
case "\$remote_cmd" in
  *".upload."*)
    if [ "\${STUB_SSH_INTERRUPT_UPLOAD:-}" = "drop" ]; then
      echo "ssh: simulated connection reset mid-upload" >&2
      exit 255
    elif [ "\${STUB_SSH_INTERRUPT_UPLOAD:-}" = "truncate" ]; then
      # Pipe only the first 32 bytes into the real origin upload transaction to prove server-side rejection & cleanup.
      "$REAL_HEAD" -c 32 | "$REAL_SH" -c "\$remote_cmd"
      exit \$?
    fi
    ;;
esac
exec "$REAL_SH" -c "\$remote_cmd"
EOF

  "$REAL_CHMOD" +x \
    "$CASE_DIR/stub-lib.sh" \
    "$CASE_DIR/bin/plutil" \
    "$CASE_DIR/bin/codesign" \
    "$CASE_DIR/bin/xcrun" \
    "$CASE_DIR/bin/spctl" \
    "$CASE_DIR/bin/lipo" \
    "$CASE_DIR/bin/ditto" \
    "$CASE_DIR/bin/ssh"

  start_origin_server "$CASE_DIR/origin" "$CASE_DIR/origin.port" "$CASE_DIR/corrupt.json"
  ORIGIN_PORT=$STARTED_PORT
  ORIGIN_URL="http://127.0.0.1:$ORIGIN_PORT"
}

# Build a synthetic verified signed/notarized Voice Agent.app fixture.
# Usage: make_app_fixture <out_app_dir> <version> <build> <channel> <feed_url> <pub_key> [team_id] [arch] [min_macos] [verify_bool] [signed_feed_bool] [bundle_id]
make_app_fixture() {
  local app_dir=$1
  local ver=$2
  local build=$3
  local ch=$4
  local feed_url=$5
  local pub_key=$6
  local team_id=${7:-ABCDE12345}
  local arch=${8:-arm64}
  local min_macos=${9:-26.0}
  local verify_bool=${10:-true}
  local signed_feed_bool=${11:-true}
  local bundle_id=${12:-com.jasonweddington.voice-agent}

  "$REAL_RM" -rf "$app_dir"
  local fw="$app_dir/Contents/Frameworks/Sparkle.framework"
  "$REAL_MKDIR" -p \
    "$app_dir/Contents/MacOS" \
    "$app_dir/Contents/Resources" \
    "$fw/Versions/B/Resources" \
    "$fw/Versions/B/XPCServices/Installer.xpc/Contents/MacOS" \
    "$fw/Versions/B/XPCServices/Downloader.xpc/Contents/MacOS" \
    "$fw/Versions/B/Updater.app/Contents/MacOS"

  printf 'synthetic-voice-agent-binary-%s-b%s-%s\n' "$ver" "$build" "$ch" > "$app_dir/Contents/MacOS/voice-agent-app"
  printf '%s\n' "$arch" > "$app_dir/Contents/MacOS/voice-agent-app.arch"
  printf '#!/bin/sh\n' > "$fw/Versions/B/Sparkle"
  printf 'arm64 x86_64\n' > "$fw/Versions/B/Sparkle.arch"
  printf '#!/bin/sh\n' > "$fw/Versions/B/Autoupdate"
  printf '#!/bin/sh\n' > "$fw/Versions/B/Updater.app/Contents/MacOS/Updater"
  printf '#!/bin/sh\n' > "$fw/Versions/B/XPCServices/Installer.xpc/Contents/MacOS/Installer"
  printf '#!/bin/sh\n' > "$fw/Versions/B/XPCServices/Downloader.xpc/Contents/MacOS/Downloader"
  "$REAL_CHMOD" 755 \
    "$app_dir/Contents/MacOS/voice-agent-app" \
    "$fw/Versions/B/Sparkle" \
    "$fw/Versions/B/Autoupdate" \
    "$fw/Versions/B/Updater.app/Contents/MacOS/Updater" \
    "$fw/Versions/B/XPCServices/Installer.xpc/Contents/MacOS/Installer" \
    "$fw/Versions/B/XPCServices/Downloader.xpc/Contents/MacOS/Downloader"
  "$REAL_LN" -s "B" "$fw/Versions/Current"
  "$REAL_LN" -s "Versions/Current/Sparkle" "$fw/Sparkle"
  "$REAL_LN" -s "Versions/Current/Resources" "$fw/Resources"

  printf '%s' "$team_id" > "$app_dir/Contents/.stub-team-id"
  printf '%s' "$bundle_id" > "$app_dir/Contents/.stub-bundle-id"

  local verify_xml=""
  if [ "$verify_bool" = "true" ]; then
    verify_xml="<key>SUVerifyUpdateBeforeExtraction</key><true/>"
  elif [ "$verify_bool" = "false" ]; then
    verify_xml="<key>SUVerifyUpdateBeforeExtraction</key><false/>"
  fi
  local signed_feed_xml=""
  if [ "$signed_feed_bool" = "true" ]; then
    signed_feed_xml="<key>SURequireSignedFeed</key><true/>"
  elif [ "$signed_feed_bool" = "false" ]; then
    signed_feed_xml="<key>SURequireSignedFeed</key><false/>"
  fi

  "$REAL_CAT" > "$app_dir/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleIdentifier</key>
	<string>${bundle_id}</string>
	<key>CFBundleExecutable</key>
	<string>voice-agent-app</string>
	<key>CFBundleShortVersionString</key>
	<string>${ver}</string>
	<key>CFBundleVersion</key>
	<string>${build}</string>
	<key>LSMinimumSystemVersion</key>
	<string>${min_macos}</string>
	<key>SUFeedURL</key>
	<string>${feed_url}</string>
	<key>SUPublicEDKey</key>
	<string>${pub_key}</string>
	${verify_xml}
	${signed_feed_xml}
	<key>CFBundleURLTypes</key>
	<array>
		<dict>
			<key>CFBundleVersion</key>
			<string>nested-should-be-ignored</string>
		</dict>
	</array>
</dict>
</plist>
EOF
}

run_pub() {
  local env_pairs=()
  while [ $# -gt 0 ]; do
    case "$1" in
      --env)
        env_pairs[${#env_pairs[@]}]=$2
        shift 2
        ;;
      --)
        shift
        break
        ;;
      *)
        echo "internal bug: unexpected arg to run_pub: $1" >&2
        exit 99
        ;;
    esac
  done

  LAST_OUT="$CASE_DIR/stdout.txt"
  LAST_ERR="$CASE_DIR/stderr.txt"
  : > "$LAST_OUT"
  : > "$LAST_ERR"

  local rc=0
  (
    cd "$CASE_DIR/repo"
    env -i \
      HOME="$CASE_DIR/home" \
      TMPDIR="$CASE_DIR/tmp" \
      PATH="$CASE_DIR/bin" \
      STUB_LOG="$STUB_LOG" \
      ${env_pairs[@]+"${env_pairs[@]}"} \
      "$REAL_BASH" scripts/publish-mac-update.sh "$@"
  ) >"$LAST_OUT" 2>"$LAST_ERR" || rc=$?
  LAST_RC=$rc
}

# =============================================================================
# 1. CLI usage & config fail-closed validation
# =============================================================================
setup_case "cli-and-config"
run_pub -- bogus-cmd
if [ "$LAST_RC" -ne 2 ]; then
  fail_case "unknown subcommand exits 2" "got $LAST_RC"
else
  pass_case "unknown subcommand exits 2 before touching origin"
fi

run_pub -- publish --app "$CASE_DIR/a.app" --archive "$CASE_DIR/a.zip"
if [ "$LAST_RC" -ne 2 ]; then
  fail_case "mutually exclusive --app and --archive exits 2" "got $LAST_RC"
else
  pass_case "mutually exclusive --app and --archive exits 2"
fi

make_app_fixture "$CASE_DIR/bundles/dup.app" "0.21.0" "30" "stable" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB"

# Reject loopback http:// when --allow-loopback-http is omitted, and reject non-loopback http:// even with it.
run_pub -- publish \
  --transport local \
  --base-url "$ORIGIN_URL" \
  --remote-root "$CASE_DIR/origin" \
  --team-id ABCDE12345 \
  \
  --public-ed-key "$STABLE_PUB" \
  --private-ed-key-file "$STABLE_PRIV" \
  --app "$CASE_DIR/bundles/dup.app"
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "loopback http rejected without flag" "expected failure"
else
  pass_case "rejects http:// loopback URL unless --allow-loopback-http is explicitly passed"
fi

run_pub -- publish \
  --transport local \
  --allow-loopback-http \
  --base-url "http://updates.example.test/voice-agent" \
  --remote-root "$CASE_DIR/origin" \
  --team-id ABCDE12345 \
  \
  --public-ed-key "$STABLE_PUB" \
  --private-ed-key-file "$STABLE_PRIV" \
  --app "$CASE_DIR/bundles/dup.app"
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "non-loopback http rejected even with flag" "expected failure"
else
  pass_case "rejects non-loopback http:// URL even with --allow-loopback-http"
fi

# Malformed config line must be rejected without executing shell syntax.
printf 'touch %s/pwned\n' "$CASE_DIR" > "$CASE_DIR/bad.env"
run_pub -- publish --config "$CASE_DIR/bad.env" --allow-loopback-http --app "$CASE_DIR/bundles/dup.app"
if [ "$LAST_RC" -eq 0 ] || [ -e "$CASE_DIR/pwned" ]; then
  fail_case "malformed config line rejected safely" "exit $LAST_RC"
else
  pass_case "rejects malformed config file line without executing it"
fi

# =============================================================================
# 2. Stable sequence: 0.21.0 b30 -> 0.21.1 b31 (archive input, PEM key)
#    with independent Sparkle 2.10.1 feed & enclosure Ed25519 verification
# =============================================================================
setup_case "stable-sequence"
"$REAL_CAT" > "$CASE_DIR/publish.env" <<EOF
# Synthetic external publish config (never shell-sourced)
VOICE_AGENT_PUBLISH_TRANSPORT=local
VOICE_AGENT_PUBLISH_BASE_URL=$ORIGIN_URL
VOICE_AGENT_PUBLISH_REMOTE_ROOT=$CASE_DIR/origin
VOICE_AGENT_PUBLISH_TEAM_ID=ABCDE12345
VOICE_AGENT_SIGN_IDENTITY=Developer ID Application: Example Corp (ABCDE12345)
VOICE_AGENT_PUBLISH_PUBLIC_ED_KEY=$STABLE_PUB
VOICE_AGENT_PUBLISH_PRIVATE_ED_KEY_FILE=$STABLE_PRIV
EOF

make_app_fixture "$CASE_DIR/bundles/stable-30.app" "0.21.0" "30" "stable" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB"
run_pub -- publish \
  --config "$CASE_DIR/publish.env" \
  --allow-loopback-http \
  \
  --target live \
  --tag v0.21.0 \
  --release-notes "Initial stable release 0.21.0" \
  --app "$CASE_DIR/bundles/stable-30.app"
if [ "$LAST_RC" -ne 0 ]; then
  fail_case "publish Stable 0.21.0 b30" "exit $LAST_RC: $("$REAL_CAT" "$LAST_ERR")"
elif ! "$REAL_NODE" "$INDEP_VERIFY_JS" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB" "$OTHER_PUB" "0.21.0" "30" "stable" >/dev/null; then
  fail_case "independent verify Stable 0.21.0 b30" "signature or enclosure verification failed"
else
  pass_case "publishes Stable 0.21.0 b30 and independently verifies Sparkle 2.10.1 feed + enclosure Ed25519 signatures"
fi

# Publish Stable 0.21.1 b31 (also exercising --archive input and PEM private key file!).
make_app_fixture "$CASE_DIR/bundles/Voice Agent.app" "0.21.1" "31" "stable" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB"
"$REAL_TAR" -C "$CASE_DIR/bundles" -cf "$CASE_DIR/bundles/Voice-Agent-0.21.1-b31-in.zip" "Voice Agent.app"
run_pub -- publish \
  --config "$CASE_DIR/publish.env" \
  --allow-loopback-http \
  \
  --target live \
  --tag v0.21.1 \
  --private-ed-key-file "$STABLE_PEM" \
  --archive "$CASE_DIR/bundles/Voice-Agent-0.21.1-b31-in.zip"
if [ "$LAST_RC" -ne 0 ]; then
  fail_case "publish Stable 0.21.1 b31 hotfix" "exit $LAST_RC: $("$REAL_CAT" "$LAST_ERR")"
elif ! verify_json=$("$REAL_NODE" "$INDEP_VERIFY_JS" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB" "$OTHER_PUB" "0.21.1" "31" "stable"); then
  fail_case "independent verify Stable 0.21.1 b31" "signature or enclosure verification failed"
elif [ ! -f "$CASE_DIR/origin/stable/releases/0.21.0-b30/Voice-Agent-0.21.0-b30.zip" ]; then
  fail_case "previous Stable archive retained" "0.21.0-b30 archive disappeared"
else
  pass_case "publishes Stable 0.21.1 b31 after b30 and keeps the b30 archive available"
fi

# =============================================================================
# 3. Reject reused release tag in same channel after original is no longer head
# =============================================================================
make_app_fixture "$CASE_DIR/bundles/stable-32-retag.app" "0.21.0" "32" "stable" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB"
stable_before_sha=$(sha256_file "$CASE_DIR/origin/stable/appcast.xml")
run_pub -- publish \
  --config "$CASE_DIR/publish.env" \
  --allow-loopback-http \
  \
  --target live \
  --tag v0.21.0 \
  --app "$CASE_DIR/bundles/stable-32-retag.app"
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "reused non-head tag rejected" "expected non-zero exit"
elif [ -e "$CASE_DIR/origin/stable/releases/0.21.0-b32" ]; then
  fail_case "reused non-head tag rejected" "archive directory should not have been created"
elif [ "$(sha256_file "$CASE_DIR/origin/stable/appcast.xml")" != "$stable_before_sha" ]; then
  fail_case "reused non-head tag rejected" "live appcast changed"
else
  pass_case "rejects reused release tag v0.21.0 in stable after v0.21.0 is no longer head"
fi

# =============================================================================
# 4. Reject equal/lower numeric builds against live head AND already-reserved builds
# =============================================================================
for bad_b in 31 30 29; do
  make_app_fixture "$CASE_DIR/bundles/stable-bad-b${bad_b}.app" "0.21.2" "$bad_b" "stable" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB"
  run_pub -- publish \
    --config "$CASE_DIR/publish.env" \
    --allow-loopback-http \
    \
    --target live \
    --tag "v0.21.2-try${bad_b}" \
    --app "$CASE_DIR/bundles/stable-bad-b${bad_b}.app"
  if [ "$LAST_RC" -eq 0 ]; then
    fail_case "reject equal/lower build b${bad_b}" "expected failure against live head b31"
  elif [ -e "$CASE_DIR/origin/stable/releases/0.21.2-b${bad_b}" ]; then
    fail_case "reject equal/lower build b${bad_b}" "archive uploaded despite rejected build"
  elif [ "$(sha256_file "$CASE_DIR/origin/stable/appcast.xml")" != "$stable_before_sha" ]; then
    fail_case "reject equal/lower build b${bad_b}" "live appcast modified"
  else
    pass_case "rejects non-increasing build b${bad_b} against live head b31 before upload"
  fi
done

# Publish candidate 0.21.2 b32 (leaves live appcast.xml byte-for-byte identical),
# then prove another release cannot reuse reserved build b32!
make_app_fixture "$CASE_DIR/bundles/stable-32-cand.app" "0.21.2" "32" "stable" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB"
run_pub -- publish \
  --config "$CASE_DIR/publish.env" \
  --allow-loopback-http \
  \
  --target candidate \
  --tag v0.21.2 \
  --app "$CASE_DIR/bundles/stable-32-cand.app"
if [ "$LAST_RC" -ne 0 ]; then
  fail_case "publish candidate 0.21.2 b32" "exit $LAST_RC: $("$REAL_CAT" "$LAST_ERR")"
elif [ "$(sha256_file "$CASE_DIR/origin/stable/appcast.xml")" != "$stable_before_sha" ]; then
  fail_case "candidate leaves live untouched" "live stable/appcast.xml changed!"
elif ! cand_verify=$("$REAL_NODE" "$INDEP_VERIFY_JS" "$ORIGIN_URL/stable/candidate-appcast.xml" "$STABLE_PUB" "$OTHER_PUB" "0.21.2" "32" "stable"); then
  fail_case "independent verify candidate 0.21.2 b32" "candidate verification failed"
else
  pass_case "publishing candidate 0.21.2 b32 leaves live appcast byte-for-byte identical"
fi

# Attempt to reuse reserved build b32 for a different release (0.21.3 b32).
make_app_fixture "$CASE_DIR/bundles/stable-32-conflict.app" "0.21.3" "32" "stable" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB"
run_pub -- publish \
  --config "$CASE_DIR/publish.env" \
  --allow-loopback-http \
  \
  --target live \
  --tag v0.21.3 \
  --app "$CASE_DIR/bundles/stable-32-conflict.app"
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "reject reserved build b32" "expected failure when b32 is reserved for 0.21.2"
elif [ -e "$CASE_DIR/origin/stable/releases/0.21.3-b32" ]; then
  fail_case "reject reserved build b32" "archive uploaded for conflicting reserved build"
else
  pass_case "rejects build b32 already reserved for another release in stable"
fi

# =============================================================================
# 5. Promote candidate 0.21.2 b32 to live using IDENTICAL immutable archive
# =============================================================================
cand_archive_path="$CASE_DIR/origin/stable/releases/0.21.2-b32/Voice-Agent-0.21.2-b32.zip"
cand_archive_sha=$(sha256_file "$cand_archive_path")
cand_archive_inode=$("$REAL_NODE" -e 'const s = require("fs").statSync(process.argv[1]); process.stdout.write(`${s.ino}:${s.mtimeMs}:${s.size}`);' "$cand_archive_path")
cand_ed_sig=$("$REAL_NODE" -e 'process.stdout.write(JSON.parse(process.argv[1]).head.edSignature)' "$cand_verify")
cand_url=$("$REAL_NODE" -e 'process.stdout.write(JSON.parse(process.argv[1]).head.enclosureUrl)' "$cand_verify")

run_pub -- promote \
  --config "$CASE_DIR/publish.env" \
  --allow-loopback-http \
  \
  --release 0.21.2-b32
if [ "$LAST_RC" -ne 0 ]; then
  fail_case "promote candidate 0.21.2-b32" "exit $LAST_RC: $("$REAL_CAT" "$LAST_ERR")"
elif ! live_verify=$("$REAL_NODE" "$INDEP_VERIFY_JS" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB" "$OTHER_PUB" "0.21.2" "32" "stable"); then
  fail_case "independent verify promoted 0.21.2 b32" "live verification failed"
else
  live_ed_sig=$("$REAL_NODE" -e 'process.stdout.write(JSON.parse(process.argv[1]).head.edSignature)' "$live_verify")
  live_url=$("$REAL_NODE" -e 'process.stdout.write(JSON.parse(process.argv[1]).head.enclosureUrl)' "$live_verify")
  live_archive_inode=$("$REAL_NODE" -e 'const s = require("fs").statSync(process.argv[1]); process.stdout.write(`${s.ino}:${s.mtimeMs}:${s.size}`);' "$cand_archive_path")
  if [ "$live_ed_sig" != "$cand_ed_sig" ] || [ "$live_url" != "$cand_url" ] || \
     [ "$live_archive_inode" != "$cand_archive_inode" ] || \
     [ "$(sha256_file "$cand_archive_path")" != "$cand_archive_sha" ]; then
    fail_case "promote exact-byte identity" "archive URL, signature, or on-disk file changed during promote"
  else
    pass_case "promotes candidate 0.21.2 b32 to live using identical immutable archive already served by origin"
  fi
fi

# Stale candidate promotion must be rejected once a higher live build advances the head.
make_app_fixture "$CASE_DIR/bundles/stable-33-cand.app" "0.21.3" "33" "stable" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB"
run_pub -- publish --config "$CASE_DIR/publish.env" --allow-loopback-http --target candidate --app "$CASE_DIR/bundles/stable-33-cand.app"
[ "$LAST_RC" -eq 0 ] || fail_case "stale candidate setup b33" "$("$REAL_CAT" "$LAST_ERR")"
make_app_fixture "$CASE_DIR/bundles/stable-34-live.app" "0.21.4" "34" "stable" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB"
run_pub -- publish --config "$CASE_DIR/publish.env" --allow-loopback-http --target live --app "$CASE_DIR/bundles/stable-34-live.app"
[ "$LAST_RC" -eq 0 ] || fail_case "stale candidate setup live b34" "$("$REAL_CAT" "$LAST_ERR")"
live_34_sha=$(sha256_file "$CASE_DIR/origin/stable/appcast.xml")
run_pub -- promote --config "$CASE_DIR/publish.env" --allow-loopback-http --release 0.21.3-b33
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "stale candidate promote rejected" "expected failure promoting b33 when live head is b34"
elif [ "$(sha256_file "$CASE_DIR/origin/stable/appcast.xml")" != "$live_34_sha" ]; then
  fail_case "stale candidate promote rejected" "live appcast changed"
else
  pass_case "rejects promoting stale candidate b33 after live head advanced to b34"
fi

# =============================================================================
# 6. Simultaneous promotions with same expected live digest -> exactly one wins
# =============================================================================
setup_case "concurrent-promotions"
"$REAL_CAT" > "$CASE_DIR/publish.env" <<EOF
VOICE_AGENT_PUBLISH_TRANSPORT=local
VOICE_AGENT_PUBLISH_BASE_URL=$ORIGIN_URL
VOICE_AGENT_PUBLISH_REMOTE_ROOT=$CASE_DIR/origin
VOICE_AGENT_PUBLISH_TEAM_ID=ABCDE12345
VOICE_AGENT_PUBLISH_PUBLIC_ED_KEY=$STABLE_PUB
VOICE_AGENT_PUBLISH_PRIVATE_ED_KEY_FILE=$STABLE_PRIV
EOF

make_app_fixture "$CASE_DIR/bundles/b30.app" "0.21.0" "30" "stable" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB"
run_pub -- publish --config "$CASE_DIR/publish.env" --allow-loopback-http --target live --app "$CASE_DIR/bundles/b30.app"
[ "$LAST_RC" -eq 0 ] || { fail_case "concurrent setup b30" "$("$REAL_CAT" "$LAST_ERR")"; }

live_base_sha=$(sha256_file "$CASE_DIR/origin/stable/appcast.xml")

make_app_fixture "$CASE_DIR/bundles/b31.app" "0.21.1" "31" "stable" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB"
run_pub -- publish --config "$CASE_DIR/publish.env" --allow-loopback-http --target candidate --app "$CASE_DIR/bundles/b31.app"
[ "$LAST_RC" -eq 0 ] || { fail_case "concurrent setup cand b31" "$("$REAL_CAT" "$LAST_ERR")"; }

make_app_fixture "$CASE_DIR/bundles/b32.app" "0.21.2" "32" "stable" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB"
run_pub -- publish --config "$CASE_DIR/publish.env" --allow-loopback-http --target candidate --app "$CASE_DIR/bundles/b32.app"
[ "$LAST_RC" -eq 0 ] || { fail_case "concurrent setup cand b32" "$("$REAL_CAT" "$LAST_ERR")"; }

rc_a=0
rc_b=0
(
  cd "$CASE_DIR/repo"
  env -i HOME="$CASE_DIR/home" TMPDIR="$CASE_DIR/tmp" PATH="$CASE_DIR/bin" STUB_LOG="$STUB_LOG" \
    "$REAL_BASH" scripts/publish-mac-update.sh promote \
      --config "$CASE_DIR/publish.env" --allow-loopback-http \
      --release 0.21.1-b31 --expected-live-sha256 "$live_base_sha"
) >"$CASE_DIR/race-a.out" 2>"$CASE_DIR/race-a.err" &
pid_a=$!

(
  cd "$CASE_DIR/repo"
  env -i HOME="$CASE_DIR/home" TMPDIR="$CASE_DIR/tmp" PATH="$CASE_DIR/bin" STUB_LOG="$STUB_LOG" \
    "$REAL_BASH" scripts/publish-mac-update.sh promote \
      --config "$CASE_DIR/publish.env" --allow-loopback-http \
      --release 0.21.2-b32 --expected-live-sha256 "$live_base_sha"
) >"$CASE_DIR/race-b.out" 2>"$CASE_DIR/race-b.err" &
pid_b=$!

wait "$pid_a" || rc_a=$?
wait "$pid_b" || rc_b=$?

wins=0
winner_ver=""
winner_build=""
if [ "$rc_a" -eq 0 ]; then
  wins=$((wins + 1))
  winner_ver="0.21.1"
  winner_build="31"
fi
if [ "$rc_b" -eq 0 ]; then
  wins=$((wins + 1))
  winner_ver="0.21.2"
  winner_build="32"
fi

if [ "$wins" -ne 1 ]; then
  fail_case "simultaneous promotions CAS" "expected exactly 1 winner, got wins=$wins (rc_a=$rc_a, rc_b=$rc_b)"
elif [ -e "$CASE_DIR/origin/stable/.publish.lock" ]; then
  fail_case "simultaneous promotions CAS" "lock file left behind"
elif ! "$REAL_NODE" "$INDEP_VERIFY_JS" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB" "" "$winner_ver" "$winner_build" "stable" >/dev/null; then
  fail_case "simultaneous promotions CAS" "winning live feed failed independent verification"
elif [ "$(sha256_file "$CASE_DIR/origin/stable/appcast.xml")" = "$live_base_sha" ]; then
  fail_case "simultaneous promotions CAS" "live appcast did not advance"
else
  pass_case "simultaneous promotions with same expected live digest allow exactly one winner (b$winner_build) and clean lock"
fi

# =============================================================================
# 7. SSH command boundary exercising identical origin transaction
# =============================================================================
setup_case "ssh-transport-boundary"
make_app_fixture "$CASE_DIR/bundles/ssh-b10.app" "0.21.0" "10" "stable" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB"
: > "$STUB_LOG"
run_pub -- publish \
  --transport ssh \
  --ssh-target publisher@origin.example.test \
  --ssh-port 2222 \
  --remote-root "$CASE_DIR/origin" \
  --base-url "$ORIGIN_URL" \
  --allow-loopback-http \
  --team-id ABCDE12345 \
  \
  --target candidate \
  --public-ed-key "$STABLE_PUB" \
  --private-ed-key-file "$STABLE_PRIV" \
  --app "$CASE_DIR/bundles/ssh-b10.app"
if [ "$LAST_RC" -ne 0 ]; then
  fail_case "ssh publish candidate" "exit $LAST_RC: $("$REAL_CAT" "$LAST_ERR")"
elif ! grep -Fq "ssh<SEP>-o<SEP>BatchMode=yes<SEP>-T<SEP>-p<SEP>2222<SEP>--<SEP>publisher@origin.example.test<SEP>" "$STUB_LOG"; then
  fail_case "ssh publish candidate" "expected exact ssh BatchMode/port/target args in stub log"
elif ! "$REAL_NODE" "$INDEP_VERIFY_JS" "$ORIGIN_URL/stable/candidate-appcast.xml" "$STABLE_PUB" "$OTHER_PUB" "0.21.0" "10" "stable" >/dev/null; then
  fail_case "ssh publish candidate verify" "candidate verification failed"
else
  pass_case "SSH transport boundary executes origin read/upload/commit transaction for candidate publish"
fi

: > "$STUB_LOG"
run_pub -- promote \
  --transport ssh \
  --ssh-target publisher@origin.example.test \
  --ssh-port 2222 \
  --remote-root "$CASE_DIR/origin" \
  --base-url "$ORIGIN_URL" \
  --allow-loopback-http \
  \
  --release 0.21.0-b10 \
  --public-ed-key "$STABLE_PUB" \
  --private-ed-key-file "$STABLE_PRIV"
if [ "$LAST_RC" -ne 0 ]; then
  fail_case "ssh promote candidate" "exit $LAST_RC: $("$REAL_CAT" "$LAST_ERR")"
elif grep -Fq ".upload." "$STUB_LOG"; then
  fail_case "ssh promote no re-upload" "promote unexpectedly invoked archive upload over SSH"
elif ! "$REAL_NODE" "$INDEP_VERIFY_JS" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB" "$OTHER_PUB" "0.21.0" "10" "stable" >/dev/null; then
  fail_case "ssh promote verify" "promoted live feed failed verification"
else
  pass_case "SSH transport boundary promotes candidate to live without re-uploading immutable archive"
fi

# =============================================================================
# 8. Interrupted archive upload preserves prior live appcast byte for byte
# =============================================================================
prior_live_sha=$(sha256_file "$CASE_DIR/origin/stable/appcast.xml")
make_app_fixture "$CASE_DIR/bundles/ssh-b11.app" "0.21.1" "11" "stable" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB"

for interrupt_mode in truncate drop; do
  run_pub --env "STUB_SSH_INTERRUPT_UPLOAD=$interrupt_mode" -- publish \
    --transport ssh \
    --ssh-target publisher@origin.example.test \
    --remote-root "$CASE_DIR/origin" \
    --base-url "$ORIGIN_URL" \
    --allow-loopback-http \
    --team-id ABCDE12345 \
    \
    --target live \
    --public-ed-key "$STABLE_PUB" \
    --private-ed-key-file "$STABLE_PRIV" \
    --app "$CASE_DIR/bundles/ssh-b11.app"
  leftover_tmp=$(find "$CASE_DIR/origin/stable" -name '.upload.*.tmp' 2>/dev/null || true)
  if [ "$LAST_RC" -eq 0 ]; then
    fail_case "interrupted upload ($interrupt_mode)" "expected failure"
  elif [ -f "$CASE_DIR/origin/stable/releases/0.21.1-b11/Voice-Agent-0.21.1-b11.zip" ]; then
    fail_case "interrupted upload ($interrupt_mode)" "partial archive should not have been published"
  elif [ -n "$leftover_tmp" ]; then
    fail_case "interrupted upload ($interrupt_mode)" "leftover .upload.*.tmp: $leftover_tmp"
  elif [ "$(sha256_file "$CASE_DIR/origin/stable/appcast.xml")" != "$prior_live_sha" ]; then
    fail_case "interrupted upload ($interrupt_mode)" "prior live appcast.xml was modified!"
  else
    pass_case "interrupted archive upload ($interrupt_mode) cleans partial upload and preserves prior live appcast byte for byte"
  fi
done

# =============================================================================
# 9. Corrupted archive served over loopback rejected before swapping any appcast
# =============================================================================
setup_case "corrupted-served-archive"
make_app_fixture "$CASE_DIR/bundles/b20.app" "0.21.0" "20" "stable" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB"
run_pub -- publish \
  --transport local --remote-root "$CASE_DIR/origin" --base-url "$ORIGIN_URL" --allow-loopback-http \
  --team-id ABCDE12345 --target live \
  --public-ed-key "$STABLE_PUB" --private-ed-key-file "$STABLE_PRIV" \
  --app "$CASE_DIR/bundles/b20.app"
[ "$LAST_RC" -eq 0 ] || fail_case "corrupt setup b20" "$("$REAL_CAT" "$LAST_ERR")"
live_sha_before=$(sha256_file "$CASE_DIR/origin/stable/appcast.xml")

printf '{"corruptPath":"/stable/releases/0.21.1-b21/Voice-Agent-0.21.1-b21.zip"}\n' > "$CASE_DIR/corrupt.json"
make_app_fixture "$CASE_DIR/bundles/b21.app" "0.21.1" "21" "stable" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB"
run_pub -- publish \
  --transport local --remote-root "$CASE_DIR/origin" --base-url "$ORIGIN_URL" --allow-loopback-http \
  --team-id ABCDE12345 --target live \
  --public-ed-key "$STABLE_PUB" --private-ed-key-file "$STABLE_PRIV" \
  --app "$CASE_DIR/bundles/b21.app"
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "corrupted served archive rejected (live)" "expected failure when loopback serves corrupted bytes"
elif [ "$(sha256_file "$CASE_DIR/origin/stable/appcast.xml")" != "$live_sha_before" ]; then
  fail_case "corrupted served archive rejected (live)" "live appcast.xml was modified!"
else
  pass_case "rejects corrupted archive served over loopback before swapping live appcast"
fi

printf '{"corruptPath":"/stable/releases/0.21.2-b22/Voice-Agent-0.21.2-b22.zip"}\n' > "$CASE_DIR/corrupt.json"
make_app_fixture "$CASE_DIR/bundles/b22.app" "0.21.2" "22" "stable" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB"
run_pub -- publish \
  --transport local --remote-root "$CASE_DIR/origin" --base-url "$ORIGIN_URL" --allow-loopback-http \
  --team-id ABCDE12345 --target candidate \
  --public-ed-key "$STABLE_PUB" --private-ed-key-file "$STABLE_PRIV" \
  --app "$CASE_DIR/bundles/b22.app"
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "corrupted served archive rejected (candidate)" "expected failure"
elif [ -e "$CASE_DIR/origin/stable/candidate-appcast.xml" ]; then
  fail_case "corrupted served archive rejected (candidate)" "candidate-appcast.xml should not have been written"
else
  pass_case "rejects corrupted archive served over loopback before swapping candidate appcast"
fi

# =============================================================================
# 10. Tampered signed appcast payload rejected before trusting as channel head
# =============================================================================
setup_case "tampered-appcast-head"
make_app_fixture "$CASE_DIR/bundles/b30.app" "0.21.0" "30" "stable" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB"
run_pub -- publish \
  --transport local --remote-root "$CASE_DIR/origin" --base-url "$ORIGIN_URL" --allow-loopback-http \
  --team-id ABCDE12345 --target live \
  --public-ed-key "$STABLE_PUB" --private-ed-key-file "$STABLE_PRIV" \
  --app "$CASE_DIR/bundles/b30.app"
[ "$LAST_RC" -eq 0 ] || fail_case "tamper setup b30" "$("$REAL_CAT" "$LAST_ERR")"

"$REAL_CP" "$CASE_DIR/origin/stable/appcast.xml" "$CASE_DIR/clean-live-appcast.xml"
"$REAL_NODE" -e '
  const fs = require("fs");
  const p = process.argv[1];
  const s = fs.readFileSync(p, "utf8");
  const mutated = s.replace("<title>Version 0.21.0</title>", "<title>Version 0.21.9</title>");
  if (mutated === s) process.exit(1);
  fs.writeFileSync(p, mutated, "utf8");
' "$CASE_DIR/origin/stable/appcast.xml"
tampered_live_sha=$(sha256_file "$CASE_DIR/origin/stable/appcast.xml")

make_app_fixture "$CASE_DIR/bundles/b31.app" "0.21.1" "31" "stable" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB"
run_pub -- publish \
  --transport local --remote-root "$CASE_DIR/origin" --base-url "$ORIGIN_URL" --allow-loopback-http \
  --team-id ABCDE12345 --target live \
  --public-ed-key "$STABLE_PUB" --private-ed-key-file "$STABLE_PRIV" \
  --app "$CASE_DIR/bundles/b31.app"
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "tampered live appcast rejected" "expected failure"
elif [ -e "$CASE_DIR/origin/stable/releases/0.21.1-b31" ]; then
  fail_case "tampered live appcast rejected" "archive should not be uploaded when live head signature is invalid"
elif [ "$(sha256_file "$CASE_DIR/origin/stable/appcast.xml")" != "$tampered_live_sha" ]; then
  fail_case "tampered live appcast rejected" "tampered live appcast should not be overwritten"
else
  pass_case "rejects tampered signed live appcast payload before trusting it as channel head or uploading"
fi

# Also tamper with candidate-appcast.xml and prove promote rejects it.
"$REAL_CP" "$CASE_DIR/clean-live-appcast.xml" "$CASE_DIR/origin/stable/appcast.xml"
clean_live_sha=$(sha256_file "$CASE_DIR/origin/stable/appcast.xml")
run_pub -- publish \
  --transport local --remote-root "$CASE_DIR/origin" --base-url "$ORIGIN_URL" --allow-loopback-http \
  --team-id ABCDE12345 --target candidate \
  --public-ed-key "$STABLE_PUB" --private-ed-key-file "$STABLE_PRIV" \
  --app "$CASE_DIR/bundles/b31.app"
[ "$LAST_RC" -eq 0 ] || fail_case "tamper candidate setup" "$("$REAL_CAT" "$LAST_ERR")"

"$REAL_NODE" -e '
  const fs = require("fs");
  const p = process.argv[1];
  const s = fs.readFileSync(p, "utf8");
  const mutated = s.replace("<title>Version 0.21.1</title>", "<title>Tampered 0.21.1</title>");
  if (mutated === s) process.exit(1);
  fs.writeFileSync(p, mutated, "utf8");
' "$CASE_DIR/origin/stable/candidate-appcast.xml"

run_pub -- promote \
  --transport local --remote-root "$CASE_DIR/origin" --base-url "$ORIGIN_URL" --allow-loopback-http \
  --release 0.21.1-b31 \
  --public-ed-key "$STABLE_PUB" --private-ed-key-file "$STABLE_PRIV"
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "tampered candidate appcast rejected" "expected promote failure"
elif [ "$(sha256_file "$CASE_DIR/origin/stable/appcast.xml")" != "$clean_live_sha" ]; then
  fail_case "tampered candidate appcast rejected" "live appcast changed"
else
  pass_case "rejects tampered signed candidate appcast before promoting to live"
fi

# =============================================================================
# 11. Independent pre-upload rejections: Team ID, channel, channel key,
#     executable architecture, and unsupported minimum macOS version
# =============================================================================
check_preupload_reject() {
  local id=$1
  local app_dir=$2
  shift 2
  run_pub "$@" -- publish \
    --transport local --remote-root "$CASE_DIR/origin" --base-url "$ORIGIN_URL" --allow-loopback-http \
    --team-id ABCDE12345 --target live \
    --public-ed-key "$STABLE_PUB" --private-ed-key-file "$STABLE_PRIV" \
    --app "$app_dir"
  if [ "$LAST_RC" -eq 0 ]; then
    fail_case "pre-upload reject ($id)" "expected non-zero exit"
  elif [ -e "$CASE_DIR/origin/stable/releases" ]; then
    fail_case "pre-upload reject ($id)" "archive directory was created despite pre-upload failure"
  elif [ -e "$CASE_DIR/origin/stable/appcast.xml" ]; then
    fail_case "pre-upload reject ($id)" "appcast.xml was created despite pre-upload failure"
  else
    pass_case "rejects $id before archive upload"
  fi
}

setup_case "preupload-security-rejections"
make_app_fixture "$CASE_DIR/bundles/bad-team.app" "0.21.0" "40" "stable" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB" "WRONG99999"
check_preupload_reject "mismatched Team ID" "$CASE_DIR/bundles/bad-team.app"

make_app_fixture "$CASE_DIR/bundles/bad-feed-url.app" "0.21.0" "40" "stable" "$ORIGIN_URL/other/appcast.xml" "$STABLE_PUB"
check_preupload_reject "SUFeedURL other than <base>/stable/appcast.xml" "$CASE_DIR/bundles/bad-feed-url.app"

make_app_fixture "$CASE_DIR/bundles/bad-key.app" "0.21.0" "40" "stable" "$ORIGIN_URL/stable/appcast.xml" "$OTHER_PUB"
check_preupload_reject "wrong Ed25519 public key" "$CASE_DIR/bundles/bad-key.app"

make_app_fixture "$CASE_DIR/bundles/bad-arch.app" "0.21.0" "40" "stable" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB" "ABCDE12345" "x86_64"
check_preupload_reject "wrong executable architecture (x86_64 vs arm64)" "$CASE_DIR/bundles/bad-arch.app"

make_app_fixture "$CASE_DIR/bundles/bad-macos-high.app" "0.21.0" "40" "stable" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB" "ABCDE12345" "arm64" "99.0"
check_preupload_reject "unsupported minimum macOS version (too high: 99.0)" "$CASE_DIR/bundles/bad-macos-high.app"

make_app_fixture "$CASE_DIR/bundles/bad-macos-low.app" "0.21.0" "40" "stable" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB" "ABCDE12345" "arm64" "10.15"
check_preupload_reject "unsupported minimum macOS version (too low: 10.15)" "$CASE_DIR/bundles/bad-macos-low.app"

make_app_fixture "$CASE_DIR/bundles/bad-verify-bool.app" "0.21.0" "40" "stable" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB" "ABCDE12345" "arm64" "26.0" "false" "true"
check_preupload_reject "SUVerifyUpdateBeforeExtraction=false" "$CASE_DIR/bundles/bad-verify-bool.app"

make_app_fixture "$CASE_DIR/bundles/bad-signed-feed-bool.app" "0.21.0" "40" "stable" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB" "ABCDE12345" "arm64" "26.0" "true" "false"
check_preupload_reject "SURequireSignedFeed=false" "$CASE_DIR/bundles/bad-signed-feed-bool.app"

make_app_fixture "$CASE_DIR/bundles/bad-bundle-id.app" "0.21.0" "40" "stable" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB" "ABCDE12345" "arm64" "26.0" "true" "true" "com.other.app"
check_preupload_reject "mismatched bundle identifier" "$CASE_DIR/bundles/bad-bundle-id.app"

make_app_fixture "$CASE_DIR/bundles/valid-for-tool-fail.app" "0.21.0" "40" "stable" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB"
check_preupload_reject "codesign verify failure" "$CASE_DIR/bundles/valid-for-tool-fail.app" --env "STUB_CODESIGN_VERIFY_EXIT=1"
check_preupload_reject "stapler validate failure" "$CASE_DIR/bundles/valid-for-tool-fail.app" --env "STUB_STAPLER_EXIT=1"
check_preupload_reject "spctl assess failure" "$CASE_DIR/bundles/valid-for-tool-fail.app" --env "STUB_SPCTL_EXIT=1"

# =============================================================================
# 12. Host-to-host feed transition preserving same channel and Ed25519 public key
# =============================================================================
setup_case "host-to-host-transition"
start_origin_server "$CASE_DIR/origin-new" "$CASE_DIR/origin-new.port" "$CASE_DIR/corrupt-new.json"
NEW_ORIGIN_PORT=$STARTED_PORT
NEW_ORIGIN_URL="http://127.0.0.1:$NEW_ORIGIN_PORT"

# 12a. Publish initial Stable 0.21.0 b30 on old origin.
make_app_fixture "$CASE_DIR/bundles/old-b30.app" "0.21.0" "30" "stable" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB"
run_pub -- publish \
  --transport local --remote-root "$CASE_DIR/origin" --base-url "$ORIGIN_URL" --allow-loopback-http \
  --team-id ABCDE12345 --target live \
  --public-ed-key "$STABLE_PUB" --private-ed-key-file "$STABLE_PRIV" \
  --app "$CASE_DIR/bundles/old-b30.app"
[ "$LAST_RC" -eq 0 ] || fail_case "transition setup old b30" "$("$REAL_CAT" "$LAST_ERR")"

# 12b. Transition fixture b31 carrying new host's same-channel SUFeedURL.
make_app_fixture "$CASE_DIR/bundles/transition-b31.app" "0.21.1" "31" "stable" "$NEW_ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB"

# Must be rejected without --transition-feed-url.
run_pub -- publish \
  --transport local --remote-root "$CASE_DIR/origin" --base-url "$ORIGIN_URL" --allow-loopback-http \
  --team-id ABCDE12345 --target live \
  --public-ed-key "$STABLE_PUB" --private-ed-key-file "$STABLE_PRIV" \
  --app "$CASE_DIR/bundles/transition-b31.app"
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "transition requires explicit flag" "expected rejection without --transition-feed-url"
else
  pass_case "rejects different-host SUFeedURL unless --transition-feed-url is explicitly passed"
fi

# Must reject off-path --transition-feed-url.
run_pub -- publish \
  --transport local --remote-root "$CASE_DIR/origin" --base-url "$ORIGIN_URL" --allow-loopback-http \
  --team-id ABCDE12345 --target live \
  --transition-feed-url "$NEW_ORIGIN_URL/other/appcast.xml" \
  --public-ed-key "$STABLE_PUB" --private-ed-key-file "$STABLE_PRIV" \
  --app "$CASE_DIR/bundles/transition-b31.app"
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "transition rejects off-path feed" "expected rejection for /other/appcast.xml"
else
  pass_case "rejects off-path --transition-feed-url"
fi

# Publish transition build b31 to old origin.
run_pub -- publish \
  --transport local --remote-root "$CASE_DIR/origin" --base-url "$ORIGIN_URL" --allow-loopback-http \
  --team-id ABCDE12345 --target live \
  --transition-feed-url "$NEW_ORIGIN_URL/stable/appcast.xml" \
  --public-ed-key "$STABLE_PUB" --private-ed-key-file "$STABLE_PRIV" \
  --app "$CASE_DIR/bundles/transition-b31.app"
if [ "$LAST_RC" -ne 0 ]; then
  fail_case "publish transition b31 on old origin" "exit $LAST_RC: $("$REAL_CAT" "$LAST_ERR")"
else
  pass_case "publishes signed same-channel host-transition build b31 on old origin"
fi

# Publish follow-up build b32 on new origin using the ORIGINAL Stable Ed25519 keypair.
make_app_fixture "$CASE_DIR/bundles/new-b32.app" "0.21.2" "32" "stable" "$NEW_ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB"
run_pub -- publish \
  --transport local --remote-root "$CASE_DIR/origin-new" --base-url "$NEW_ORIGIN_URL" --allow-loopback-http \
  --team-id ABCDE12345 --target live \
  --public-ed-key "$STABLE_PUB" --private-ed-key-file "$STABLE_PRIV" \
  --app "$CASE_DIR/bundles/new-b32.app"
if [ "$LAST_RC" -ne 0 ]; then
  fail_case "publish b32 on new origin" "exit $LAST_RC: $("$REAL_CAT" "$LAST_ERR")"
fi

# Follow old origin's signed enclosure -> extract transition fixture -> read its SUFeedURL -> verify new origin feed with original public key!
transition_zip="$CASE_DIR/downloaded-transition-b31.zip"
transition_extract="$CASE_DIR/extracted-transition-b31"
"$REAL_MKDIR" -p "$transition_extract"
if ! "$REAL_NODE" "$INDEP_VERIFY_JS" "$ORIGIN_URL/stable/appcast.xml" "$STABLE_PUB" "$OTHER_PUB" "0.21.1" "31" "stable" "$transition_zip" >/dev/null; then
  fail_case "follow old origin transition enclosure" "old origin verification or archive download failed"
else
  "$REAL_TAR" -C "$transition_extract" -xf "$transition_zip"
  extracted_plist="$transition_extract/transition-b31.app/Contents/Info.plist"
  extracted_feed_url=$("$REAL_NODE" -e '
    const fs = require("fs");
    const xml = fs.readFileSync(process.argv[1], "utf8");
    const getStr = (k) => {
      const m = xml.match(new RegExp(`<key>${k}</key>\\s*<string>([^<]+)</string>`));
      return m ? m[1] : "";
    };
    const build = Number(getStr("CFBundleVersion"));
    const pub = getStr("SUPublicEDKey");
    const feed = getStr("SUFeedURL");
    if (build !== 31 || pub !== process.argv[2]) {
      console.error("unexpected transition plist metadata", { build, pub });
      process.exit(1);
    }
    process.stdout.write(feed);
  ' "$extracted_plist" "$STABLE_PUB")
  if [ "$extracted_feed_url" != "$NEW_ORIGIN_URL/stable/appcast.xml" ]; then
    fail_case "transition fixture carries new host SUFeedURL" "expected $NEW_ORIGIN_URL/stable/appcast.xml, got $extracted_feed_url"
  elif ! "$REAL_NODE" "$INDEP_VERIFY_JS" "$extracted_feed_url" "$STABLE_PUB" "$OTHER_PUB" "0.21.2" "32" "stable" >/dev/null; then
    fail_case "verify new origin feed with original public key" "new origin feed/enclosure verification failed"
  else
    pass_case "follows old channel signed enclosure to b31 carrying new host SUFeedURL and verifies b32 at new origin with original public key"
  fi
fi

# =============================================================================
# 13. Stale lock recovery (unlock-lock)
# =============================================================================
setup_case "stale-lock-recovery"
"$REAL_MKDIR" -p "$CASE_DIR/origin/stable"
now_epoch=$("$REAL_DATE" +%s)
"$REAL_CAT" > "$CASE_DIR/origin/stable/.publish.lock" <<EOF
pid=999999
host=crashed-host
channel=stable
operation=publish-live-0.21.0-b30
acquired_epoch=$((now_epoch - 10))
EOF

run_pub -- unlock-lock --transport local --remote-root "$CASE_DIR/origin" --min-age-secs 300
if [ "$LAST_RC" -eq 0 ] || [ ! -f "$CASE_DIR/origin/stable/.publish.lock" ]; then
  fail_case "unlock-lock respects min-age-secs" "should refuse to remove fresh lock"
else
  pass_case "unlock-lock refuses to remove lock newer than --min-age-secs"
fi

run_pub -- unlock-lock --transport local --remote-root "$CASE_DIR/origin" --force
if [ "$LAST_RC" -ne 0 ] || [ -e "$CASE_DIR/origin/stable/.publish.lock" ]; then
  fail_case "unlock-lock --force removes stale lock" "exit $LAST_RC"
else
  pass_case "unlock-lock --force removes confirmed stale lock cleanly"
fi

echo "test-mac-updates: $pass_count passed, $fail_count failed" >&2
if [ "$fail_count" -ne 0 ]; then
  exit 1
fi
exit 0
