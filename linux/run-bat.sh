#!/usr/bin/env bash
# Runs the batch lines it reads on stdin with Proton, from the Crucysian folder seen
# as drive K:\. (Under Z:\ Wine shows the home folder as a junction, because Steam's
# container mounts it, and the server refuses to start: "client statistics ancestor
# is not an ordinary directory".)
# Usage: echo 'bin\crucysian-builder.exe ... > _local\out.txt 2>&1' | linux/run-bat.sh
source "$(dirname "${BASH_SOURCE[0]}")/common.sh"
# A new prefix is created by Proton first; the K: drive goes in afterwards.
if [[ ! -f "$CRUCYSIAN_PREFIX/version" ]]; then
  echo "Creating the Proton prefix (once, about a minute)..." >&2
  "$L/proton-run.sh" cmd /c exit </dev/null >>"$RUN/proton.log" 2>&1
fi
mkdir -p "$CRUCYSIAN_PREFIX/pfx/dosdevices" "$CRUCYSIAN_DIR/_local"
ln -sfn "$CRUCYSIAN_DIR" "$CRUCYSIAN_PREFIX/pfx/dosdevices/k:"
B="$CRUCYSIAN_DIR/_local/linux-run-$$.bat"
{ printf '@echo off\r\nK:\r\ncd \\\r\n'; sed 's/\r$//; s/$/\r/'; } > "$B"
"$L/proton-run.sh" --cwd "$CRUCYSIAN_DIR" cmd /c "K:\\_local\\$(basename "$B")" </dev/null >>"$RUN/proton.log" 2>&1
rc=$?
rm -f "$B"
exit $rc
