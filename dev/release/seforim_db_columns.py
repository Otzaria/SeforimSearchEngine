"""Which published seforim.db files lack a column the apps read (issue #55, maintainer's request:
does any seforim.db with db_schema_version >= 8 lack book.contentHash?).

usage: python -I -X utf8 dev/release/seforim_db_columns.py <work dir> [--min-tag-version N] [--whole-files]

For every Otzaria/SeforimLibrary library release (tag v<N>-<stamp>, N >= --min-tag-version,
default 0), every seforim database asset (a .db.zst, or one split by a .manifest.json) is
read (schema_meta's db_schema_version, PRAGMA table_info(book)) and deleted. Prints one DB line
per file and a summary; GH_TOKEN, when set, is used for the API.

Both answers sit in the first pages of the file, so only the start of the archive is downloaded
and unpacked (read_head). A file whose start does not answer is downloaded whole, checked against
its sha256 and unpacked, as every file is with --whole-files.
"""
import http.client
import json
import os
import re
import shutil
import sqlite3
import sys
import urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "full-library-runs"))
from find_or_download_seforim_db import download, unzstd  # noqa: E402

API = "https://api.github.com/repos/Otzaria/SeforimLibrary/releases?per_page=100&page={}"
HEAD_FIRST, HEAD_LAST = 1 << 20, 1 << 28  # unpacked bytes at the first and the last try of read_head
MAX_PAGE = 1 << 16  # SQLite's largest page size; every page size divides it


def get_json(url):
    r = urllib.request.Request(url, headers={"Accept": "application/vnd.github+json", "User-Agent": "seforim-check"})
    if os.environ.get("GH_TOKEN"):
        r.add_header("Authorization", "Bearer " + os.environ["GH_TOKEN"])
    with urllib.request.urlopen(r, timeout=60) as f:
        return json.load(f)


def releases():
    page = 1
    while True:
        batch = get_json(API.format(page))
        if not batch:
            return
        yield from batch
        page += 1


def read(db, partial=False):
    """(db_schema_version, book columns). partial: raises where a missing page could be the reason."""
    c = sqlite3.connect(f"{db.absolute().as_uri()}?mode=ro", uri=True)
    try:
        try:
            v = c.execute("SELECT value FROM schema_meta WHERE key = 'db_schema_version'").fetchone()
            version = v[0] if v else None
        except sqlite3.Error as e:
            if partial:
                raise
            version = f"no schema_meta ({e})"
        cols = [r[1] for r in c.execute("PRAGMA table_info(book)")]
        if partial and (version is None or not cols):
            raise sqlite3.DatabaseError("no version or no book columns in the pages read")
        return version, cols
    finally:
        c.close()


def read_head(urls, db):
    """read() from the start of the archive (its parts' urls in order), or None: read the whole file.

    The pages not unpacked yet are a hole of zeros up to the size the database header states. SQLite
    never takes a zero page for data: a b-tree page of type 0 and a cut overflow chain are both
    reported as corruption, and then more is unpacked. Only whole pages are written, since a page
    cut in the middle could pass for a valid one.
    """
    try:
        from compression import zstd
    except ImportError:
        return None

    dec, done, next_try = zstd.ZstdDecompressor(), 0, HEAD_FIRST
    try:
        with open(db, "w+b") as o:
            for url in urls:
                req = urllib.request.Request(url, headers={"User-Agent": "seforim-check"})
                with urllib.request.urlopen(req, timeout=120) as r:
                    while data := r.read(1 << 18):
                        while data or not dec.needs_input:
                            chunk = dec.decompress(data, min(1 << 20, next_try - done))
                            data = b""
                            if dec.eof:
                                data = dec.unused_data
                                dec = zstd.ZstdDecompressor()
                            o.write(chunk)
                            done += len(chunk)
                            if done != next_try:
                                continue
                            o.seek(0)
                            header = o.read(100)
                            # Old or inconsistent headers cannot tell us how large the file is.
                            if (header[:16] != b"SQLite format 3\x00"
                                    or header[24:28] != header[92:96]):
                                return None
                            page = int.from_bytes(header[16:18], "big")
                            if page == 1:
                                page = MAX_PAGE
                            size = page * int.from_bytes(header[28:32], "big")
                            if size == 0:
                                return None
                            o.seek(done)
                            if size > done:
                                o.truncate(size)
                            try:
                                found = read(db, partial=True)
                            except sqlite3.Error:
                                if done == HEAD_LAST:
                                    return None
                                next_try = min(done * 4, HEAD_LAST)
                            else:
                                print(f"  read from the first {done / 1e6:,.0f} MB of {size / 1e6:,.0f} MB", flush=True)
                                return found
    except (OSError, EOFError, http.client.HTTPException, zstd.ZstdError) as e:
        print(f"  reading the start failed: {e}", flush=True)
    return None


def main(argv):
    work = Path(argv[0])
    work.mkdir(parents=True, exist_ok=True)
    min_v = int(argv[argv.index("--min-tag-version") + 1]) if "--min-tag-version" in argv else 0
    whole_files = "--whole-files" in argv
    rows, failed = [], []
    for rel in releases():
        m = re.fullmatch(r"v(\d+)-\d+", rel["tag_name"])
        if not m or int(m.group(1)) < min_v:
            continue
        assets = {a["name"]: a for a in rel["assets"]}
        dbs = sorted({n.removesuffix(".manifest.json") for n in assets
                      if re.fullmatch(r"seforim[^/]*\.db\.zst(\.manifest\.json)?", n)})
        print(f"RELEASE {rel['tag_name']}: {' '.join(dbs) or 'no database asset'}", flush=True)
        for name in dbs:
            arc, db = work / name, work / "check.db"
            parts = []
            try:
                man = None if name in assets else get_json(assets[name + ".manifest.json"]["browser_download_url"])
                names = [p["name"] for p in man["parts"]] if man else [name]
                found = None if whole_files else read_head([assets[n]["browser_download_url"] for n in names], db)
                if found is None:
                    if man:
                        for p in man["parts"]:
                            pp = work / p["name"]
                            download(assets[p["name"]]["browser_download_url"], pp, p["size"], p.get("sha256"))
                            parts.append(pp)
                        with open(arc, "wb") as o:
                            for pp in parts:
                                with open(pp, "rb") as i:
                                    shutil.copyfileobj(i, o, 1 << 22)
                                pp.unlink()
                    else:
                        a = assets[name]
                        download(a["browser_download_url"], arc, a["size"], (a.get("digest") or "").removeprefix("sha256:") or None)
                    unzstd(arc, db)
                    arc.unlink()
                    found = read(db)
                version, cols = found
                has = "contentHash" in cols
                rows.append((rel["tag_name"], name, version, has))
                print(f"DB {rel['tag_name']} {name} db_schema_version={version} contentHash={has} book_columns={','.join(cols)}", flush=True)
            except Exception as e:  # reported, the other files still checked
                failed.append(f"{rel['tag_name']} {name}: {e}")
                print(f"::error::{rel['tag_name']} {name}: {e}", flush=True)
            finally:
                for p in [arc, db, work / "check.db.part", work / "check.db-wal", work / "check.db-shm", *parts]:
                    if p.exists():
                        p.unlink()
    print("\nSUMMARY (tag, asset, db_schema_version, has book.contentHash)")
    for r in rows:
        print("  " + " | ".join(str(x) for x in r))
    lacking = [r for r in rows if not r[3]]
    print(f"LACKING contentHash: {len(lacking)} of {len(rows)}: " + "; ".join(f"{r[0]} {r[1]} (v{r[2]})" for r in lacking))
    if failed:
        print("UNREAD: " + "; ".join(failed))
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
