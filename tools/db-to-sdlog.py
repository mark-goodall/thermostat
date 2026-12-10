#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
"""Convert thermostat-backend's database into the dashboard's SD card log.

    tools/db-to-sdlog.py thermostat.db OUT [--merge CARD/LOG] [--zones Upstairs,Downstairs] [--force]

Writes OUT/LOG/YYYYMMDD.PB, one file per local day, as the dashboard logs readings: length-delimited
protobuf `Sample`s (crates/dashboard-core/history.proto) in time order. Copy OUT/LOG onto the card's
root with the dashboard off; it reads the last day back at the first reading after it starts.

The database is opened read-only, so the server can keep running. Readings keep their zones in the
order the thermostat published them, which is the order the dashboard plots them in; `--zones`
gives the order by name instead (a reading without one of them gets that zone empty, shown as a
gap; zones not listed are dropped).

`--merge CARD/LOG` reads the card's own log files (copied off it) and keeps each of its readings
that is more than 30 s from every reading in the database, so the files cover the times the server
missed. Without it, a day file written here replaces the card's file for that day.
"""

import argparse
import sqlite3
import sys
from collections import Counter, defaultdict
from datetime import UTC, datetime, timedelta
from pathlib import Path

MAX_ZONES = 4  # dashboard-core's status::MAX_ZONES
MAX_NAME = 64  # bytes, its ZoneName
MERGE_WINDOW_S = 30


# Protobuf wire format, as dashboard-core/src/history.rs writes it: fields in number order,
# proto3 defaults (0, false, empty) left out, `optional` fields present when set.
def varint(n: int) -> bytes:
    out = bytearray()
    while True:
        b = n & 0x7F
        n >>= 7
        if n:
            out.append(b | 0x80)
        else:
            out.append(b)
            return bytes(out)


def sint32(n: int) -> bytes:
    return varint(((n << 1) ^ (n >> 31)) & 0xFFFFFFFF)


def tag(field: int, wire: int) -> bytes:
    return varint(field << 3 | wire)


def centi(value: float | None) -> int | None:
    # As history.rs's centi(): hundredths, rounded half away from zero.
    if value is None:
        return None
    return int(value * 100 + (-0.5 if value < 0 else 0.5))


def encode_zone(temperature, setpoint, output, humidity, name: str) -> bytes:
    z = bytearray()
    if (t := centi(temperature)) is not None:
        z += tag(1, 0) + sint32(t)
    if (s := centi(setpoint)) is not None:
        z += tag(2, 0) + sint32(s)
    if output:
        z += tag(3, 0) + b"\x01"
    if (h := centi(humidity)) is not None:
        z += tag(4, 0) + sint32(h)
    if name:
        raw = name.encode()
        if len(raw) > MAX_NAME:
            sys.exit(f"zone name {name!r} is longer than {MAX_NAME} bytes")
        z += tag(5, 2) + varint(len(raw)) + raw
    return bytes(z)


def encode_record(utc: int, offset_min: int, zones: list[bytes], output_disabled: bool) -> bytes:
    m = bytearray()
    if utc:
        m += tag(1, 0) + varint(utc)
    if offset_min:
        m += tag(2, 0) + sint32(offset_min)
    for z in zones:
        m += tag(3, 2) + varint(len(z)) + z
    if output_disabled:
        m += tag(4, 0) + b"\x01"
    return varint(len(m)) + bytes(m)


def read_varint(b: bytes, i: int) -> tuple[int, int]:
    n = shift = 0
    while True:
        if i >= len(b):
            raise ValueError("truncated varint")
        c = b[i]
        i += 1
        n |= (c & 0x7F) << shift
        shift += 7
        if not c & 0x80:
            return n, i


def card_records(data: bytes) -> list[tuple[int, int, bytes]]:
    """(utc, offset_min, record) for each record in a card file, stopping at one that doesn't
    decode (a write cut short), as the dashboard does."""
    out = []
    i = 0
    while i < len(data):
        try:
            length, start = read_varint(data, i)
            end = start + length
            if end > len(data):
                raise ValueError("truncated record")
            utc = offset = 0
            j = start
            while j < end:
                key, j = read_varint(data, j)
                field, wire = key >> 3, key & 7
                if wire == 0:
                    value, j = read_varint(data, j)
                    if field == 1:
                        utc = value
                    elif field == 2:
                        offset = (value >> 1) ^ -(value & 1)
                elif wire == 2:
                    n, j = read_varint(data, j)
                    j += n
                else:
                    raise ValueError(f"wire type {wire}")
            if j != end:
                raise ValueError("field runs past the record")
        except ValueError as e:
            print(f"  {len(data) - i} bytes at the end don't decode ({e}); dropped", file=sys.stderr)
            break
        out.append((utc, offset, data[i:end]))
        i = end
    return out


def file_name(utc: int, offset_min: int) -> str:
    local = datetime.fromtimestamp(utc, UTC) + timedelta(minutes=offset_min)
    return f"{local:%Y%m%d}.PB"


def read_db(path: Path, zone_order: list[str] | None) -> list[tuple[int, int, bytes]]:
    conn = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
    columns = {row[1] for row in conn.execute("PRAGMA table_info(zone_readings)")}
    if not columns:
        sys.exit(f"{path} has no zone_readings table: is it thermostat-backend's database?")
    humidity = "z.humidity" if "humidity" in columns else "NULL"  # schema version 0 has none
    rows = conn.execute(
        "SELECT r.id, r.time, r.output_disabled, z.name, z.temperature, z.setpoint, z.output, "
        f"{humidity} FROM readings r JOIN zone_readings z ON z.reading_id = r.id "
        # rowid order within a reading is the order the zones were published in.
        "ORDER BY unixepoch(r.time), r.id, z.rowid"
    )
    readings: dict[int, tuple[str, bool, list]] = {}
    for rid, time, disabled, name, temperature, setpoint, output, hum in rows:
        readings.setdefault(rid, (time, bool(disabled), []))[2].append((name, temperature, setpoint, output, hum))

    out = []
    zone_sets: Counter[tuple[str, ...]] = Counter()
    for time, disabled, zones in readings.values():
        t = datetime.fromisoformat(time)
        if t.utcoffset() is None:
            sys.exit(f"reading at {time} has no UTC offset")
        utc = int(t.timestamp())
        offset_min = int(t.utcoffset().total_seconds() // 60)
        zone_sets[tuple(z[0] for z in zones)] += 1
        if zone_order is not None:
            by_name = {z[0]: z for z in zones}
            zones = [by_name.get(n, (n, None, None, False, None)) for n in zone_order]
        if len(zones) > MAX_ZONES:
            sys.exit(f"reading at {time} has {len(zones)} zones; the dashboard keeps at most {MAX_ZONES}")
        encoded = [encode_zone(temp, sp, out_, hum, name) for name, temp, sp, out_, hum in zones]
        out.append((utc, offset_min, encode_record(utc, offset_min, encoded, disabled)))
    if len(zone_sets) > 1 and zone_order is None:
        print("The readings don't all have the same zones (the dashboard plots by position):", file=sys.stderr)
        for names, n in zone_sets.most_common():
            print(f"  {n:7} × {', '.join(names)}", file=sys.stderr)
        print("Give the order with --zones to line them up.", file=sys.stderr)
    return out


def main() -> None:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("db", type=Path, help="thermostat-backend's database")
    p.add_argument("out", type=Path, help="directory to write LOG/YYYYMMDD.PB under")
    p.add_argument("--merge", type=Path, metavar="CARD_LOG", help="the card's LOG directory, copied off it")
    p.add_argument("--zones", help="zone names in the order to plot them, comma-separated")
    p.add_argument("--force", action="store_true", help="overwrite files already in OUT/LOG")
    args = p.parse_args()

    zone_order = [z.strip() for z in args.zones.split(",")] if args.zones else None
    if zone_order is not None and not 0 < len(zone_order) <= MAX_ZONES:
        sys.exit(f"--zones takes 1 to {MAX_ZONES} names")
    from_db = read_db(args.db, zone_order)
    print(f"{args.db}: {len(from_db)} readings")

    days: dict[str, list[tuple[int, bytes]]] = defaultdict(list)
    for utc, offset, record in from_db:
        days[file_name(utc, offset)].append((utc, record))
    if args.merge:
        db_times = sorted(utc for utc, _, _ in from_db)
        kept = 0
        for path in sorted(args.merge.glob("*.PB")):
            for utc, offset, record in card_records(path.read_bytes()):
                # The nearest database reading, by bisection.
                lo, hi = 0, len(db_times)
                while lo < hi:
                    mid = (lo + hi) // 2
                    if db_times[mid] < utc:
                        lo = mid + 1
                    else:
                        hi = mid
                near = db_times[max(lo - 1, 0) : lo + 1]
                if not any(abs(t - utc) <= MERGE_WINDOW_S for t in near):
                    days[file_name(utc, offset)].append((utc, record))
                    kept += 1
        print(f"{args.merge}: {kept} card readings kept (more than {MERGE_WINDOW_S} s from any in the database)")

    log = args.out / "LOG"
    log.mkdir(parents=True, exist_ok=True)
    existing = [name for name in days if (log / name).exists()]
    if existing and not args.force:
        sys.exit(f"{log} already has {', '.join(sorted(existing))}; use --force to overwrite")
    for name in sorted(days):
        records = sorted(days[name], key=lambda r: r[0])  # stable: equal times keep their order
        (log / name).write_bytes(b"".join(r for _, r in records))
        print(f"  {name}: {len(records)} readings")


if __name__ == "__main__":
    main()
