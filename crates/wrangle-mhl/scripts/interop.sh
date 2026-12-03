#!/usr/bin/env bash
# ASC MHL interoperability gate (plan §8.5): Wrangle-written histories must
# pass `ascmhl` verification, and Wrangle must verify `ascmhl`-written ones.
#
# Needs `ascmhl` and `ascmhl-debug` on PATH (pip install ascmhl) and a built
# example: cargo build -p wrangle-mhl --example mhl_interop
#
# Usage: interop.sh <path to mhl_interop binary> [xsd dir]
set -euo pipefail

WRANGLE=$1
XSD_DIR=${2:-}
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

step() { printf '\n=== %s\n' "$*"; }
fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
# Expect a command to fail (exit non-zero).
must_fail() { if "$@"; then fail "expected failure: $*"; fi; }

make_fixture() {
  local d=$1
  mkdir -p "$d/A001/Clips/Day 1" "$d/A001/Sound" "$d/B001/Clips"
  printf 'clip one' > "$d/A001/Clips/Day 1/C001 é.mov"
  printf 'clip two %s' "$(seq 1 2000 | tr -d '\n')" > "$d/A001/Clips/C002.mov"
  printf 'sound' > "$d/A001/Sound/S001.wav"
  : > "$d/A001/empty.bin"
  printf 'b card' > "$d/B001/Clips/C001.mov"
  printf 'notes' > "$d/notes.txt"
  printf 'junk' > "$d/.DS_Store"
  printf 'junk' > "$d/A001/.DS_Store"
  printf 'tmp' > "$d/scratch.tmp"
}

xsd_check() {
  [ -n "$XSD_DIR" ] || return 0
  local f
  while IFS= read -r f; do
    ascmhl-debug xsd-schema-check -xsd "$XSD_DIR/ASCMHL.xsd" "$f"
  done < <(find "$1" -name '*.mhl')
  while IFS= read -r f; do
    ascmhl-debug xsd-schema-check -df -xsd "$XSD_DIR/ASCMHLDirectory__combined.xsd" "$f"
  done < <(find "$1" -name 'ascmhl_chain.xml')
}

# ---------------------------------------------------------------- (a)
step "(a) Wrangle writes nested history"
A="$WORK/a/Day03"
make_fixture "$A"
"$WRANGLE" create "$A/A001" --hash xxh64 --hash md5 --transfer
"$WRANGLE" create "$A/B001" --hash md5
"$WRANGLE" create "$A" --hash xxh64 --ignore '*.tmp'
"$WRANGLE" verify "$A"

step "(a) ascmhl verifies Wrangle's histories"
ascmhl-debug verify "$A"
ascmhl-debug verify "$A/A001"
ascmhl-debug verify "$A/B001"
xsd_check "$A"

step "(a) ascmhl appends to Wrangle's histories (re-checks every hash and the chain)"
ascmhl create "$A/A001" -h xxh64 -h md5
ascmhl create "$A" -h xxh64
ascmhl-debug verify "$A"
"$WRANGLE" verify "$A"

step "(a) corruption is caught by both tools"
cp "$A/A001/Sound/S001.wav" "$WORK/S001.bak"
printf 'SOUND' > "$A/A001/Sound/S001.wav"
must_fail ascmhl-debug verify "$A/A001"
must_fail "$WRANGLE" verify "$A"
cp "$WORK/S001.bak" "$A/A001/Sound/S001.wav"
"$WRANGLE" verify "$A"

# ---------------------------------------------------------------- (b)
step "(b) ascmhl writes nested history"
B="$WORK/b/Day03"
make_fixture "$B"
ascmhl create "$B/A001" -h xxh64 -h md5
ascmhl create "$B/B001" -h md5
ascmhl create "$B" -h xxh64 -i '*.tmp'
ascmhl-debug verify "$B"

step "(b) Wrangle verifies ascmhl's histories"
"$WRANGLE" verify "$B"
"$WRANGLE" verify "$B/A001"
"$WRANGLE" verify "$B/B001"

step "(b) Wrangle appends; ascmhl still verifies"
"$WRANGLE" create "$B/A001" --hash xxh64 --hash md5
ascmhl-debug verify "$B"
ascmhl create "$B/A001" -h md5
"$WRANGLE" verify "$B"
xsd_check "$B/A001"

step "(b) Wrangle detects corruption, new files and chain tampering"
printf 'clip ONE' > "$B/A001/Clips/Day 1/C001 é.mov"
must_fail "$WRANGLE" verify "$B"
printf 'clip one' > "$B/A001/Clips/Day 1/C001 é.mov"
printf 'new' > "$B/B001/Clips/C002.mov"
must_fail "$WRANGLE" verify "$B"
rm "$B/B001/Clips/C002.mov"
"$WRANGLE" verify "$B"
GEN=$(find "$B/A001/ascmhl" -name '0001_*.mhl')
sed 's/<hostname>/<hostname>x/' "$GEN" > "$WORK/tampered.mhl"
cp "$WORK/tampered.mhl" "$GEN"
must_fail "$WRANGLE" verify "$B"

# ---------------------------------------------------------------- (c)
step "(c) legacy MHL 1.1 export validates against MediaHashList_v1_1.xsd"
if [ -n "$XSD_DIR" ] && [ -f "$XSD_DIR/MediaHashList_v1_1.xsd" ]; then
  C="$WORK/c/A001"
  mkdir -p "$C/Clips"
  printf 'one' > "$C/Clips/C001.mov"
  printf 'two' > "$C/Clips/C002 é.mov"
  "$WRANGLE" create "$C" --hash xxh64 --hash md5 --transfer --ignore 'A001_????-??-??_??????.mhl'
  LEGACY=$("$WRANGLE" legacy "$C")
  # The legacy file sits in the card folder; the generation ignores it.
  ascmhl-debug verify "$C"
  "$WRANGLE" verify "$C"
  python - "$XSD_DIR/MediaHashList_v1_1.xsd" "$LEGACY" <<'PY'
import sys
from lxml import etree
XS = "{http://www.w3.org/2001/XMLSchema}"
xsd = etree.parse(sys.argv[1])
# Drop the optional xmldsig <Signature> (a remote import lxml will not fetch;
# Wrangle never writes signatures).
for el in list(xsd.iter(XS + "import", XS + "element")):
    if el.tag == XS + "import" or el.get("ref", "").endswith(":Signature"):
        el.getparent().remove(el)
schema = etree.XMLSchema(xsd)
doc = etree.parse(sys.argv[2])
if not schema.validate(doc):
    print(schema.error_log)
    sys.exit(1)
print("validated:", sys.argv[2])
PY
else
  echo "skipped (no MHL 1.1 XSD)"
fi

printf '\nAll ASC MHL interop checks passed.\n'
