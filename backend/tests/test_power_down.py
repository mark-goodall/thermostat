from datetime import UTC, datetime, timedelta

from thermostat_backend.db import Database
from thermostat_backend.pages import parse_local


def test_add_list_delete(tmp_path):
    db = Database(tmp_path / "t.db")
    now = datetime.now(UTC)
    later = db.add_power_down(now + timedelta(days=1), now + timedelta(days=1, hours=2))
    sooner = db.add_power_down(now + timedelta(hours=1), now + timedelta(hours=2))
    assert [row[0] for row in db.power_downs()] == [sooner, later]

    db.delete_power_down(sooner)
    assert [row[0] for row in db.power_downs()] == [later]


def test_prune_deletes_only_ended(tmp_path):
    db = Database(tmp_path / "t.db")
    now = datetime.now(UTC)
    db.add_power_down(now - timedelta(hours=3), now - timedelta(hours=1))  # ended
    in_progress = db.add_power_down(now - timedelta(hours=1), now + timedelta(hours=1))
    future = db.add_power_down(now + timedelta(hours=1), now + timedelta(hours=2))

    assert db.prune_power_downs(now) == 1
    assert [row[0] for row in db.power_downs()] == [in_progress, future]


def test_parse_local_uses_server_offset():
    parsed = parse_local("2026-07-01T09:30")
    assert parsed is not None
    assert parsed.utcoffset() == datetime(2026, 7, 1, 9, 30).astimezone().utcoffset()
    assert parsed.replace(tzinfo=None) == datetime(2026, 7, 1, 9, 30)


def test_parse_local_rejects_empty_and_garbage():
    assert parse_local("") is None
    assert parse_local(None) is None
    assert parse_local("tomorrow") is None
