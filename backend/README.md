# thermostat-backend

FastAPI server that records thermostat readings to SQLite. Part of the thermostat repository
(moved in from its own repository with its history); the commands below run from this `backend/`
directory.

## Run

```sh
uv run thermostat-add-user users.txt alice      # prompts for a password; creates users.txt if missing
touch api_keys.txt                              # create keys on the Users page, or add your own, one per line
uv run thermostat-backend --api-keys api_keys.txt --users users.txt --db thermostat.db --host 0.0.0.0 --port 8000
```

In both files blank lines and `#` comments are ignored. The server reads them at startup and appends to them when you add users or keys from the Users page; restart it after editing either file by hand. Users file lines are `username:scrypt$<n>$<r>$<p>$<salt>$<hash>`.

Web sessions are kept in `.nicegui/` in the working directory and end when the server restarts.

## Endpoints

### `POST /publish`

Needs `Authorization: Bearer <key>`. Returns `201 {"id": <reading id>}`, `401` for a missing or wrong key, and `422` for a malformed body.

```sh
curl -H "Authorization: Bearer $KEY" -H 'Content-Type: application/json' \
  -d '{"time":"2026-12-01T16:20:00+00:00","zones":[{"name":"Upstairs","temperature":17.8,"setpoint":17.8,"output":false}],"output_disabled":false}' \
  http://localhost:8000/publish
```

`time` is the board's local time in ISO 8601 and must include its UTC offset (`+00:00`, or `+01:00` in summer). Each zone may also have `humidity` (% RH, firmware 0.8.1 and later); it is stored as `NULL` when it is missing or `null`.

### `GET /schedule`

Needs `Authorization: Bearer <key>`. Deletes power-downs that have already ended from the table, then returns up to 4 that haven't ended and start less than 3 days from now (so one in progress is included), earliest first, or `[]`:

```json
[{"start": "2026-12-02T09:00:00+00:00", "end": "2026-12-02T13:00:00+00:00"}]
```

## Pages

- `/`: public, no login. A plot per zone of the last 24 hours (every 2nd reading), then of the last 7 days (every 5th reading), each with the most recent reading added. Zones go Upstairs first (any case), then the rest by name (`ZONE_ORDER` in `plots.py`). Each plot shows temperature and setpoint in °C on a fixed 10–35 °C scale (`TEMPERATURE_RANGE` in `plots.py`), with the output state shaded on a secondary axis and, in darker red, the times the board had its output disabled (`output_disabled`, by hand or by a power-down). After each section's zone plots, one plot shows every zone's humidity on a fixed 0–100 % RH scale (`HUMIDITY_RANGE`); zones with no humidity readings are left out, and readings without humidity show as gaps. Every plot's axes are placed identically, so the time axes line up down the page. Times are in the server's local time zone. Plotted points more than twice their usual spacing apart aren't joined, so time the board was offline shows as a gap. The sections are set by `HISTORY_VIEWS` in `pages.py`.

The other pages need a login from the users file:

- `/power-down`: add and remove scheduled power-downs. Times are entered in the server's local time zone. Power-downs that have ended stay listed until the next `GET /schedule` deletes them.
- `/users`: lists users, adds users, and creates API keys. A new key is shown once and works straight away.

Every logged-in user can do everything, including adding users. There's no way to remove users or keys from the pages; edit the files and restart.

## Database

- `readings(id, time, output_disabled)`: one row per publish.
- `zone_readings(reading_id, time, name, temperature, setpoint, output, humidity)`: one row per zone. `humidity` is `NULL` for readings without it, including everything recorded before it was added.
- `power_down(id, start_time, end_time)`: planned power-downs, indexed on `start_time`. Managed from `/power-down`.

`time` is stored as text exactly as the board sent it, with its offset. Text order is not time order across a clock change, so convert to UTC when sorting or comparing: `ORDER BY unixepoch(time)`.

### Migrations

The schema version is kept in SQLite's `PRAGMA user_version` (currently 1). A new database is created at the current version. The server refuses to start on an older database and says to run:

```sh
uv run thermostat-migrate thermostat.db     # backs up to thermostat.db.bak-<date>-<time> first; --no-backup to skip
```

It applies each missing migration in its own transaction, so a failure leaves the database at the last version that completed, and running it again on an up-to-date database does nothing. Migrations are listed in `src/thermostat_backend/migrate.py`; version 1 adds `zone_readings.humidity`.

The old server keeps working on a migrated database, so you can migrate first and then restart on the new code:

1. `uv run thermostat-migrate thermostat.db` (the running server can stay up; it just leaves `humidity` empty)
2. update the code and restart the server.

## Development

```sh
uv run pytest                                      # tests
# From the repository root (pre-commit is a dev dependency of this project):
uv run --project backend pre-commit install        # once per clone: checks on commit, tests on push
uv run --project backend pre-commit run --all-files
```

The hooks are the repository's (`../.pre-commit-config.yaml`). For the backend, the commit hooks check whitespace, YAML/TOML, private keys and large files, run ruff (lint with fixes, then format), type-check the whole backend with ty (with the locked dependencies; `--frozen` stops the hook's own uv changing `uv.lock`), and check `uv.lock` matches `pyproject.toml`. The push hook runs the tests. Ruff's settings are in `pyproject.toml`.

GitHub Actions (`../.github/workflows/ci.yml`) runs the commit hooks (job `pre-commit`) and the tests (job `backend`) on every push to `main` and every pull request.

Ruff, the uv hook and the uv in CI are pinned to set versions (ruff 0.17.6, uv 0.11.32). Upgrade them together: `pyproject.toml`, `../.pre-commit-config.yaml` and `../.github/workflows/ci.yml`. ty is pinned by the ty hook's `rev` (v1.0.0).
