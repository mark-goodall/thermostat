"""Schema migrations for the SQLite database, tracked in SQLite's `PRAGMA user_version`.

Version 0 is the schema before versioning (every database made before humidity was added).
Each migration takes the database from the version before it to its own version.

Usage: thermostat-migrate DB [--no-backup]
"""

import argparse
import sqlite3
import sys
from datetime import datetime
from pathlib import Path

# (version, description, SQL). Append new migrations; never edit applied ones.
MIGRATIONS: list[tuple[int, str, str]] = [
    (1, "add zone_readings.humidity", "ALTER TABLE zone_readings ADD COLUMN humidity REAL"),
]
LATEST_VERSION = MIGRATIONS[-1][0]


def schema_version(conn: sqlite3.Connection) -> int | None:
    """The database's schema version, or None for a new database with no tables."""
    version = conn.execute("PRAGMA user_version").fetchone()[0]
    if version == 0 and conn.execute("SELECT count(*) FROM sqlite_schema WHERE type = 'table'").fetchone()[0] == 0:
        return None
    return version


def migrate(conn: sqlite3.Connection) -> list[str]:
    """Apply every migration the database hasn't had, each in its own transaction.
    Returns what was applied (empty if already up to date)."""
    version = schema_version(conn)
    if version is None:
        raise ValueError("the database is empty; the server creates the current schema itself")
    if version > LATEST_VERSION:
        raise ValueError(f"schema version {version} is newer than the latest known, {LATEST_VERSION}")
    applied = []
    for target, description, sql in MIGRATIONS:
        if target <= version:
            continue
        # The version bump commits with the change, so a failure leaves the database as it was.
        conn.execute("BEGIN")
        try:
            conn.execute(sql)
            conn.execute(f"PRAGMA user_version = {target}")
            conn.execute("COMMIT")
        except Exception:
            conn.execute("ROLLBACK")
            raise
        applied.append(f"{version} -> {target}: {description}")
        version = target
    return applied


def backup(conn: sqlite3.Connection, db: Path) -> Path:
    """Copy the database (including anything still in its WAL) next to it, timestamped, as one
    self-contained file (rollback journal, not WAL, so it never needs -wal/-shm files)."""
    target = db.with_name(f"{db.name}.bak-{datetime.now():%Y%m%d-%H%M%S}")
    out = sqlite3.connect(target)
    try:
        conn.backup(out)
        out.execute("PRAGMA journal_mode = DELETE")
    finally:
        out.close()
    return target


def main() -> None:
    parser = argparse.ArgumentParser(description="Bring a thermostat-backend database up to the current schema")
    parser.add_argument("db", type=Path, help="SQLite database, e.g. thermostat.db")
    parser.add_argument("--no-backup", action="store_true", help="don't copy the database before migrating")
    args = parser.parse_args()
    if not args.db.is_file():
        parser.error(f"{args.db} does not exist")

    # Autocommit mode, so migrate() controls its own transactions.
    conn = sqlite3.connect(args.db, isolation_level=None)
    try:
        version = schema_version(conn)
        if version is not None and version >= LATEST_VERSION:
            print(f"{args.db} is already at schema version {version}; nothing to do")
            return
        if not args.no_backup:
            print(f"backed up to {backup(conn, args.db)}")
        try:
            applied = migrate(conn)
        except (ValueError, sqlite3.Error) as e:
            sys.exit(f"migration failed, database unchanged: {e}")
        for step in applied:
            print(f"applied {step}")
        print(f"{args.db} is now at schema version {schema_version(conn)}")
    finally:
        conn.close()
