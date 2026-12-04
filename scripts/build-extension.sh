#!/usr/bin/env bash
# Build dovetail's DuckDB extension and stamp it so DuckDB will load it.
#
#   scripts/build-extension.sh [OUT_FILE]
#
# Writes OUT_FILE, by default crates/dovetail-duckdb/target/dovetail.duckdb_extension,
# and prints its path. Keep the file name `dovetail.duckdb_extension`: DuckDB
# derives the entry point (`dovetail_init_c_api`) from it.
#
# The crate is a Cargo workspace of its own (see its Cargo.toml), built in
# release. DuckDB reads a 534-byte footer from the end of an extension file:
# a WebAssembly custom section named `duckdb_signature` holding eight 32-byte
# fields (the last unused three, then the ABI, the extension's version, the
# DuckDB C API version, the platform, and the magic `4`) and 256 bytes left for
# a signature. The build leaves the signature empty, so the extension loads only
# where `allow_unsigned_extensions` is on.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
crate="$root/crates/dovetail-duckdb"
out="${1:-$crate/target/dovetail.duckdb_extension}"

case "$(uname -s)-$(uname -m)" in
  Darwin-arm64) platform=osx_arm64; lib=libdovetail.dylib ;;
  Darwin-x86_64) platform=osx_amd64; lib=libdovetail.dylib ;;
  Linux-x86_64) platform=linux_amd64; lib=libdovetail.so ;;
  Linux-aarch64) platform=linux_arm64; lib=libdovetail.so ;;
  *) echo "build-extension: no DuckDB platform for $(uname -s) $(uname -m)" >&2; exit 1 ;;
esac

# --locked: the crate's own Cargo.lock must already resolve finetype to the
# root lock's commit, so a stale lock fails here rather than re-resolving.
cargo build --release --locked --manifest-path "$crate/Cargo.toml" >&2
built="$crate/target/release/$lib"

# macOS: the system linker can leave the symbol string table at an offset that
# is a multiple of 4 but not of 8, and dyld then refuses the library
# ("mis-aligned LINKEDIT string pool"). Pad the table to 8 on a copy, grow
# __LINKEDIT to match, and sign the copy ad hoc again, as the linker did.
if [ "$(uname -s)" = Darwin ]; then
  aligned="$crate/target/release/aligned-$lib"
  cp "$built" "$aligned"
  codesign --remove-signature "$aligned"
  python3 - "$aligned" <<'PY'
import struct, sys
path = sys.argv[1]
b = bytearray(open(path, "rb").read())
magic, _, _, _, ncmds = struct.unpack_from("<IiiII", b, 0)
assert magic == 0xFEEDFACF, "not a 64-bit Mach-O file"
off, symtab, linkedit = 32, None, None
for _ in range(ncmds):
    cmd, size = struct.unpack_from("<II", b, off)
    if cmd == 0x2:  # LC_SYMTAB
        symtab = off
    if cmd == 0x19 and b[off + 8:off + 24].rstrip(b"\0") == b"__LINKEDIT":
        linkedit = off
    off += size
stroff, strsize = struct.unpack_from("<II", b, symtab + 16)
pad = (-stroff) % 8
if pad:
    # Unsigned, the string table is the file's last bytes.
    assert stroff + strsize == len(b), "the string table is not last in the file"
    b[stroff:stroff] = b"\0" * pad
    struct.pack_into("<I", b, symtab + 16, stroff + pad)
    filesize = struct.unpack_from("<Q", b, linkedit + 48)[0] + pad
    page = 0x4000
    # segment_command_64: vmsize at 32, filesize at 48.
    struct.pack_into("<Q", b, linkedit + 32, -(-filesize // page) * page)
    struct.pack_into("<Q", b, linkedit + 48, filesize)
open(path, "wb").write(b)
PY
  codesign -s - "$aligned"
  built="$aligned"
fi

version="$(sed -n 's/^version = "\(.*\)"/\1/p' "$crate/Cargo.toml" | head -1)"

python3 - "$built" "$out" "$platform" "$version" <<'PY'
import os, sys
lib, out, platform, version = sys.argv[1:]

def field(s):
    b = s.encode("ascii")
    assert len(b) <= 32, s
    return b + b"\0" * (32 - len(b))

# The stable C API version the extension asks for (MIN_DUCKDB_VERSION in
# src/lib.rs), which is what a C_STRUCT extension's DuckDB version field names.
fields = ["", "", "", "C_STRUCT", version, "v1.2.0", platform, "4"]
footer = bytes([0x00, 0x93, 0x04, 0x10]) + b"duckdb_signature" + bytes([0x80, 0x04])
footer += b"".join(field(f) for f in fields) + b"\0" * 256
assert len(footer) == 534
tmp = out + ".tmp"
os.makedirs(os.path.dirname(os.path.abspath(out)), exist_ok=True)
with open(lib, "rb") as src, open(tmp, "wb") as dst:
    dst.write(src.read())
    dst.write(footer)
os.replace(tmp, out)
PY
echo "$out"
