"""Lists the most-downloaded Fabric mods on Modrinth and, with --download, fetches each one's newest Fabric jar.

Usage: python -I fetch_mods.py <data dir> [--content] [--download]
  default    the top 100 Fabric mods of any kind
  --content  the top 100 content mods with server-side code (no libraries or optimisation mods)
The jars are only read as zip files by scan_mixins.py, never run.
"""

CONTENT_CATEGORIES = ["technology", "adventure", "magic", "decoration", "worldgen", "mobs", "equipment", "food",
                      "storage", "transportation", "economy", "game-mechanics"]

import json
import sys
import time
import urllib.request
from pathlib import Path

API = "https://api.modrinth.com/v2"
HEADERS = {"User-Agent": "mixin-survey/0.1"}
COUNT = 100


def get(url):
    req = urllib.request.Request(url, headers=HEADERS)
    with urllib.request.urlopen(req, timeout=60) as resp:
        return resp.read()


def main():
    data = Path(sys.argv[1])
    download = "--download" in sys.argv
    data.mkdir(parents=True, exist_ok=True)
    listing = data / "mods.json"

    if listing.exists():
        mods = json.loads(listing.read_text(encoding="utf-8"))
    else:
        if "--content" in sys.argv:
            groups = [["categories:fabric"], ["project_type:mod"], [f"categories:{c}" for c in CONTENT_CATEGORIES],
                      ["server_side!=unsupported"]]
        else:
            groups = [["categories:fabric"], ["project_type:mod"]]
        facets = urllib.parse.quote(json.dumps(groups))
        hits = []
        for offset in (0, 100, 200):
            hits += json.loads(get(f"{API}/search?facets={facets}&index=downloads&limit=100&offset={offset}"))["hits"]
            if "--content" in sys.argv:
                hits = [h for h in hits if not {"library", "optimization"} & set(h["categories"])]
            if len(hits) >= COUNT:
                break
        hits = hits[:COUNT]
        mods = []
        for h in hits:
            loaders = urllib.parse.quote('["fabric"]')
            versions = json.loads(get(f"{API}/project/{h['project_id']}/version?loaders={loaders}"))
            if not versions:
                continue
            v = versions[0]
            f = next((f for f in v["files"] if f["primary"]), v["files"][0])
            mods.append({
                "slug": h["slug"],
                "downloads": h["downloads"],
                "client_side": h["client_side"],
                "server_side": h["server_side"],
                "game_versions": v["game_versions"],
                "file": f["filename"],
                "url": f["url"],
                "size": f["size"],
            })
            time.sleep(0.2)
        listing.write_text(json.dumps(mods, indent=1), encoding="utf-8")

    server = [m for m in mods if m["server_side"] != "unsupported"]
    total = sum(m["size"] for m in server)
    print(f"{len(mods)} mods, {len(server)} with server-side code: {total / 1e6:.0f} MB, "
          f"largest {max(m['size'] for m in server) / 1e6:.0f} MB")

    if download:
        jars = data / "jars"
        jars.mkdir(exist_ok=True)
        for m in mods:
            if m["server_side"] == "unsupported":
                continue  # client-only: runs on the player's Fabric client, nothing for the server to do
            dest = jars / f"{m['slug']}.jar"
            if dest.exists() and dest.stat().st_size == m["size"]:
                continue
            if not m["url"].startswith("https://cdn.modrinth.com/"):
                print("skipping non-Modrinth URL", m["slug"])
                continue
            dest.write_bytes(get(m["url"]))
        print("downloaded to", jars)


if __name__ == "__main__":
    import urllib.parse  # noqa: F401  (used above)
    main()
