#!/usr/bin/env python3
"""Migrate a legacy patelebot/ccteam home into the current grouped layout.

Two supported cases:

1. Legacy rename: ``--from-legacy`` copies ``~/.ccteam`` (or
   ``$PATELEBOT_LEGACY_HOME``) into the active home when the active home is
   empty. It never overwrites existing files; a second run is a no-op.
2. Legacy flat layout: relocate an old flat ``~/.patelebot`` layout to the
   grouped one (``web-token`` -> ``secrets/web-token`` etc.).

The Rust side is a clean break (no compat logic); this one-time, idempotent
script moves an existing home in place so you keep your config, tenants, IM
credentials, and tokens.

    OLD (flat)                       NEW (grouped)
    ~/.patelebot/web-token          ->  ~/.patelebot/secrets/web-token
    ~/.patelebot/im/credentials.json -> ~/.patelebot/secrets/im-credentials.json
    ~/.patelebot/tenants.json       ->  ~/.patelebot/secrets/users/<id>.json  (one per tenant)
    ~/.patelebot/hub-cache/         ->  ~/.patelebot/cache/hub/
    ~/.patelebot/imd/               ->  ~/.patelebot/state/im/
    ~/.patelebot/progress/          ->  ~/.patelebot/state/progress/
    ~/.patelebot/harness/           ->  ~/.patelebot/state/harness/
    ~/.patelebot/pty/               ->  ~/.patelebot/state/pty/
    (kept: config.yaml, hooks/, run/, state/{pid})
    (deleted: phases/ templates/ inbox/ control/ teams-progress.jsonl config.yaml.bak)

Usage:
    python3 scripts/migrate_ccteam_home.py [HOME]              # default ~/.patelebot
    python3 scripts/migrate_ccteam_home.py --from-legacy [HOME]
    python3 scripts/migrate_ccteam_home.py --dry-run [HOME]

Run `patelebot stop` first. Re-running is safe (already-moved items are skipped).
"""

import json
import os
import shutil
import sys
from pathlib import Path

DRY = "--dry-run" in sys.argv
FROM_LEGACY = "--from-legacy" in sys.argv
ARGS = [a for a in sys.argv[1:] if not a.startswith("-")]
HOME = Path(ARGS[0]).expanduser() if ARGS else Path.home() / ".patelebot"

# (old relative path, new relative path) — a directory or a single file.
MOVES = [
    ("web-token", "secrets/web-token"),
    ("im/credentials.json", "secrets/im-credentials.json"),
    ("hub-cache", "cache/hub"),
    ("imd", "state/im"),
    ("progress", "state/progress"),
    ("harness", "state/harness"),
    ("pty", "state/pty"),
]
# Dead orchestrator-/teams-era leftovers (removed, not moved).
DELETE = ["phases", "templates", "inbox", "control", "teams-progress.jsonl",
          "config.yaml.bak", "im"]


def log(msg):
    print(("[dry-run] " if DRY else "") + msg)


def copy_legacy():
    """Copy missing top-level entries from ``~/.ccteam`` into HOME."""
    src = Path(os.environ.get("PATELEBOT_LEGACY_HOME", str(Path.home() / ".ccteam"))).expanduser()
    if not src.is_dir() or src.resolve() == HOME.resolve():
        return
    HOME.mkdir(parents=True, exist_ok=True)
    for entry in sorted(src.iterdir(), key=lambda p: p.name):
        dst = HOME / entry.name
        if dst.exists():
            log(f"legacy: keep existing {entry.name}")
            continue
        log(f"legacy: copy {entry.name}")
        if DRY:
            continue
        if entry.is_dir():
            shutil.copytree(entry, dst, symlinks=True)
        else:
            shutil.copy2(entry, dst)


def move(old_rel, new_rel):
    old, new = HOME / old_rel, HOME / new_rel
    if not old.exists():
        return
    if new.exists():
        log(f"skip {old_rel} → {new_rel} (target exists)")
        return
    log(f"move {old_rel} → {new_rel}")
    if DRY:
        return
    new.parent.mkdir(parents=True, exist_ok=True)
    shutil.move(str(old), str(new))


def split_tenants():
    """tenants.json (one array) → secrets/users/<id>.json (one 0600 file each)."""
    src = HOME / "tenants.json"
    if not src.exists():
        return
    users = HOME / "secrets" / "users"
    try:
        doc = json.loads(src.read_text())
    except Exception as e:  # noqa: BLE001
        log(f"WARN could not parse {src}: {e}; leaving it in place")
        return
    tenants = doc.get("tenants", []) if isinstance(doc, dict) else []
    log(f"split tenants.json → {len(tenants)} file(s) under secrets/users/")
    if DRY:
        return
    users.mkdir(parents=True, exist_ok=True)
    os.chmod(users, 0o700)
    for t in tenants:
        tid = t.get("id")
        if not tid:
            continue
        out = users / f"{tid}.json"
        out.write_text(json.dumps(t, indent=2, ensure_ascii=False))
        os.chmod(out, 0o600)
    src.unlink()


def harden_secrets():
    sec = HOME / "secrets"
    if not sec.exists() or DRY:
        return
    os.chmod(sec, 0o700)
    for name in ("web-token", "im-credentials.json"):
        p = sec / name
        if p.exists():
            os.chmod(p, 0o600)


def relabel_session_owners():
    """v0.8.20 W8 — the owner namespace was renamed web: -> user: and the new
    visibility pool matches `owner.channel == "user"`. Session owners persisted
    by the OLD daemon still say `web:` -> they would be ACL-hidden after upgrade
    (e.g. web-created sessions vanish from the telegram view). Relabel the
    session OWNERS in the moved state/im/gateway-state.json (channel web->user;
    keep chat_id). Leave current_session / reply_to / other frontend chats alone
    -- those stay on their real delivery channel ("web")."""
    gs = HOME / "state" / "im" / "gateway-state.json"
    if not gs.exists():
        return
    try:
        d = json.loads(gs.read_text())
    except Exception:
        return
    sess = d.get("sessions")
    items = list(sess.values()) if isinstance(sess, dict) else (sess or [])
    n = 0
    for s in items:
        ow = s.get("owner") if isinstance(s, dict) else None
        if isinstance(ow, dict) and ow.get("channel") == "web":
            ow["channel"] = "user"
            n += 1
    if n:
        log(f"relabel {n} session owner(s) web: -> user: in state/im/gateway-state.json")
        if not DRY:
            gs.write_text(json.dumps(d, indent=2))


def main():
    if FROM_LEGACY:
        copy_legacy()
    if not HOME.exists():
        log(f"no patelebot home at {HOME}; nothing to do")
        return
    log(f"migrating {HOME}")
    for old_rel, new_rel in MOVES:
        move(old_rel, new_rel)
    split_tenants()
    relabel_session_owners()
    harden_secrets()
    for name in DELETE:
        p = HOME / name
        if p.exists():
            log(f"delete {name} (dead leftover)")
            if not DRY:
                (shutil.rmtree if p.is_dir() else os.unlink)(str(p))
    log("done." + ("" if DRY else "  Start: `patelebot start`."))


if __name__ == "__main__":
    main()
