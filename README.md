# thermostat-backend

FastAPI server that records thermostat readings to SQLite.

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

`time` is the board's local time in ISO 8601 and must include its UTC offset (`+00:00`, or `+01:00` in summer).

### `GET /schedule`

Needs `Authorization: Bearer <key>`. Deletes power-downs that have already ended from the table, then returns up to 4 that haven't ended and start less than 3 days from now (so one in progress is included), earliest first, or `[]`:

```json
[{"start": "2026-12-02T09:00:00+00:00", "end": "2026-12-02T13:00:00+00:00"}]
```

## Pages

- `/`: public, no login. A plot per zone of the last 24 hours (every 2nd reading), then of the last 7 days (every 5th reading), each with the most recent reading added. Zones go Upstairs first (any case), then the rest by name (`ZONE_ORDER` in `plots.py`). Each plot shows temperature and setpoint in °C on a fixed 10–35 °C scale (`TEMPERATURE_RANGE` in `plots.py`), with the output state shaded on a secondary axis. Times are in the server's local time zone. Plotted points more than twice their usual spacing apart aren't joined, so time the board was offline shows as a gap. The sections are set by `HISTORY_VIEWS` in `pages.py`.

The other pages need a login from the users file:

- `/power-down`: add and remove scheduled power-downs. Times are entered in the server's local time zone. Power-downs that have ended stay listed until the next `GET /schedule` deletes them.
- `/users`: lists users, adds users, and creates API keys. A new key is shown once and works straight away.

Every logged-in user can do everything, including adding users. There's no way to remove users or keys from the pages; edit the files and restart.

## Database

- `readings(id, time, output_disabled)`: one row per publish.
- `zone_readings(reading_id, time, name, temperature, setpoint, output)`: one row per zone.
- `power_down(id, start_time, end_time)`: planned power-downs, indexed on `start_time`. Managed from `/power-down`.

`time` is stored as text exactly as the board sent it, with its offset. Text order is not time order across a clock change, so convert to UTC when sorting or comparing: `ORDER BY unixepoch(time)`.

## Tests

```sh
uv run pytest
```
