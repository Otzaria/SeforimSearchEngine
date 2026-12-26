"""Copies the test programs `cargo test --no-run --message-format=json` built, under their plain names.

    cargo test ... --no-run --message-format=json-render-diagnostics | keep_test_binaries.py <folder> <test>...

cargo names them <test>-<hash>, which only the build knows. Exits 1 when a named test was not built.
"""
import json
import os
import shutil
import sys

folder, names = sys.argv[1], sys.argv[2:]
found = {}
for line in sys.stdin:
    if not line.startswith("{"):
        print(line, end="")
        continue
    m = json.loads(line)
    if m.get("reason") == "compiler-artifact" and m.get("executable") and "test" in m["target"]["kind"]:
        found[m["target"]["name"]] = m["executable"]
missing = [n for n in names if n not in found]
if missing or not names:
    sys.exit(f"not built: {', '.join(missing) or 'no test named'}")
os.makedirs(folder, exist_ok=True)
for n in names:
    to = os.path.join(folder, n + (".exe" if found[n].endswith(".exe") else ""))
    shutil.copy2(found[n], to)
    print(f"{n}: {to} ({os.path.getsize(to) / 1e6:.0f} MB)")
