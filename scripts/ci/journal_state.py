#!/usr/bin/env python3
"""Prints what a segcap data folder's journal says, as one JSON object, for
scripts/ci-tray.ps1: every session with its state and its segments' states,
and whether each segment's file is on disk. Opens the journal read-only, so
it can look while the app runs.

  python journal_state.py DATA_DIR
"""

import json
import os
import pathlib
import sqlite3
import sys


def main():
    data = sys.argv[1]
    path = os.path.join(data, "journal.sqlite3")
    if not os.path.exists(path):
        print(json.dumps({"journal": False, "sessions": []}))
        return 0
    uri = pathlib.Path(os.path.abspath(path)).as_uri() + "?mode=ro"
    db = sqlite3.connect(uri, uri=True, timeout=5)
    sessions = []
    for sid, state, started in db.execute("SELECT id, state, started_at FROM sessions ORDER BY started_at, id"):
        segs = []
        for idx, sstate, spath, epath, sha, size in db.execute(
            "SELECT idx, state, path, events_path, sha256, size_bytes FROM segments WHERE session_id = ? ORDER BY idx",
            (sid,),
        ):
            full = spath if os.path.isabs(spath) else os.path.join(data, spath)
            events = epath if os.path.isabs(epath) else os.path.join(data, epath)
            segs.append(
                {
                    "idx": idx,
                    "state": sstate,
                    "path": full,
                    "events_path": events,
                    "sha256": sha,
                    "size_bytes": size,
                    "on_disk": os.path.isfile(full),
                }
            )
        sessions.append({"id": sid, "state": state, "started_at": started, "segments": segs})
    db.close()
    print(json.dumps({"journal": True, "sessions": sessions}))
    return 0


if __name__ == "__main__":
    sys.exit(main())
