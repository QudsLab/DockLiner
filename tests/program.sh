# program FILE VERSION : a bin.json that names FILE, for tests before a release exists
BIN="${BIN:-$SRC/target/release/dockliner}"
program() {
  python3 - "$1" "$2" <<'P'
import hashlib, json, platform, sys
m = {"aarch64": "arm64"}.get(platform.machine(), platform.machine())
json.dump({"version": sys.argv[2], "files": {"linux-" + m: {"url": "file://" + sys.argv[1], "sha256": hashlib.sha256(open(sys.argv[1], "rb").read()).hexdigest()}}}, open("bin.json", "w"), indent=2)
P
}
