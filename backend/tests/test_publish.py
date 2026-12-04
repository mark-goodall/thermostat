import sqlite3
from datetime import UTC, datetime, timedelta, timezone

import pytest
from fastapi.testclient import TestClient

from thermostat_backend.app import create_app
from thermostat_backend.auth import ApiKeys

SAMPLE = {
    "time": "2026-07-01T16:20:00+01:00",
    "zones": [
        {"name": "Upstairs", "temperature": 17.8, "setpoint": 17.8, "output": False},
        {"name": "Downstairs", "temperature": 18.4, "setpoint": 20.0, "output": True},
    ],
    "output_disabled": False,
}


@pytest.fixture
def db_path(tmp_path):
    return tmp_path / "test.db"


@pytest.fixture
def api_keys(tmp_path):
    keys_file = tmp_path / "keys.txt"
    keys_file.write_text("# thermostat keys\nkey-one\n\n  key-two  \n")
    return ApiKeys(keys_file)


@pytest.fixture
def client(api_keys, db_path):
    return TestClient(create_app(api_keys, db_path))


def test_created_api_key_works_immediately(client, api_keys):
    key = api_keys.create(created_by="alice")
    r = client.post("/publish", json=SAMPLE, headers={"Authorization": f"Bearer {key}"})
    assert r.status_code == 201


@pytest.mark.parametrize(
    ("body", "expected"),
    [
        # Captured from upstairs.local on firmware 0.8.1.
        (
            '{"thermostat":"upstairs","time":"2026-12-02T10:57:04+00:00","zones":[{"name":"Zone 1",'
            '"temperature":17.8,"setpoint":20.0,"humidity":60.0,"output":true}],"output_disabled":false}',
            60.0,
        ),
        # Firmware before 0.8.1 sends no humidity; a sensor without it sends null.
        (
            '{"time":"2026-12-02T10:38:47+00:00","zones":[{"name":"Zone 1","temperature":17.9,'
            '"setpoint":20.0,"output":true}],"output_disabled":false}',
            None,
        ),
        (
            '{"time":"2026-12-02T10:38:47+00:00","zones":[{"name":"Zone 1","temperature":17.9,'
            '"setpoint":20.0,"humidity":null,"output":true}],"output_disabled":false}',
            None,
        ),
    ],
)
def test_publish_records_humidity(client, db_path, body, expected):
    r = client.post(
        "/publish",
        content=body,
        headers={"Authorization": "Bearer key-one", "Content-Type": "application/json"},
    )
    assert r.status_code == 201
    row = sqlite3.connect(db_path).execute("SELECT name, humidity FROM zone_readings").fetchone()
    assert row == ("Zone 1", expected)


@pytest.mark.parametrize("key", ["key-one", "key-two"])
def test_publish_records_reading(client, db_path, key):
    r = client.post("/publish", json=SAMPLE, headers={"Authorization": f"Bearer {key}"})
    assert r.status_code == 201
    reading_id = r.json()["id"]

    conn = sqlite3.connect(db_path)
    assert conn.execute("SELECT time, output_disabled FROM readings WHERE id = ?", (reading_id,)).fetchone() == (
        "2026-07-01T16:20:00+01:00",
        0,
    )
    rows = conn.execute(
        "SELECT time, name, temperature, setpoint, output FROM zone_readings WHERE reading_id = ? ORDER BY name",
        (reading_id,),
    ).fetchall()
    assert rows == [
        ("2026-07-01T16:20:00+01:00", "Downstairs", 18.4, 20.0, 1),
        ("2026-07-01T16:20:00+01:00", "Upstairs", 17.8, 17.8, 0),
    ]


@pytest.mark.parametrize("time", ["2026-12-01T16:20:00", "not a time", None])
def test_publish_rejects_bad_time(client, db_path, time):
    body = {**SAMPLE, "time": time} if time is not None else {k: v for k, v in SAMPLE.items() if k != "time"}
    r = client.post("/publish", json=body, headers={"Authorization": "Bearer key-one"})
    assert r.status_code == 422
    assert sqlite3.connect(db_path).execute("SELECT COUNT(*) FROM readings").fetchone() == (0,)


@pytest.mark.parametrize("headers", [{}, {"Authorization": "Bearer wrong"}, {"Authorization": "Basic key-one"}])
def test_publish_rejects_bad_auth(client, db_path, headers):
    r = client.post("/publish", json=SAMPLE, headers=headers)
    assert r.status_code == 401
    assert sqlite3.connect(db_path).execute("SELECT COUNT(*) FROM readings").fetchone() == (0,)


def add_power_down(db_path, start: datetime, hours: float = 2) -> tuple[str, str]:
    row = (start.isoformat(timespec="seconds"), (start + timedelta(hours=hours)).isoformat(timespec="seconds"))
    with sqlite3.connect(db_path) as conn:
        conn.execute("INSERT INTO power_down (start_time, end_time) VALUES (?, ?)", row)
    return row


def test_schedule_empty(client):
    r = client.get("/schedule", headers={"Authorization": "Bearer key-one"})
    assert r.status_code == 200
    assert r.json() == []


def test_schedule_returns_next_three_days_in_order(client, db_path):
    now = datetime.now(UTC)
    bst = timezone(timedelta(hours=1))
    add_power_down(db_path, now - timedelta(hours=3), hours=2)  # already ended: excluded
    in_progress = add_power_down(db_path, now - timedelta(hours=1), hours=2)
    later = add_power_down(db_path, (now + timedelta(days=2)).astimezone(bst))
    sooner = add_power_down(db_path, now + timedelta(hours=1))
    edge = add_power_down(db_path, now + timedelta(days=3) - timedelta(minutes=1))
    add_power_down(db_path, now + timedelta(days=3, minutes=1))  # past the window: excluded

    r = client.get("/schedule", headers={"Authorization": "Bearer key-two"})
    assert r.status_code == 200
    assert r.json() == [{"start": s, "end": e} for s, e in (in_progress, sooner, later, edge)]


def test_schedule_returns_at_most_four_earliest(client, db_path):
    now = datetime.now(UTC)
    # Inserted latest first so the result order comes from the query, not insertion order.
    rows = [add_power_down(db_path, now + timedelta(hours=10 - i), hours=0.5) for i in range(6)]

    r = client.get("/schedule", headers={"Authorization": "Bearer key-one"})
    assert r.status_code == 200
    assert r.json() == [{"start": s, "end": e} for s, e in reversed(rows[2:])]


def power_down_starts(db_path) -> list[str]:
    return [r[0] for r in sqlite3.connect(db_path).execute("SELECT start_time FROM power_down ORDER BY id")]


def test_schedule_prunes_ended(client, db_path):
    now = datetime.now(UTC)
    add_power_down(db_path, now - timedelta(hours=3), hours=2)  # ended
    in_progress = add_power_down(db_path, now - timedelta(hours=1), hours=2)
    beyond_window = add_power_down(db_path, now + timedelta(days=5))

    assert client.get("/schedule", headers={"Authorization": "Bearer key-one"}).status_code == 200
    assert power_down_starts(db_path) == [in_progress[0], beyond_window[0]]


def test_schedule_rejects_bad_auth(client, db_path):
    add_power_down(db_path, datetime.now(UTC) - timedelta(hours=3), hours=2)  # ended
    assert client.get("/schedule").status_code == 401
    assert client.get("/schedule", headers={"Authorization": "Bearer wrong"}).status_code == 401
    assert len(power_down_starts(db_path)) == 1  # not pruned without a valid key


def test_publish_rejects_invalid_body(client):
    r = client.post("/publish", json={"zones": [{"name": "x"}]}, headers={"Authorization": "Bearer key-one"})
    assert r.status_code == 422
