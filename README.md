# thermostat-backend

FastAPI server that records thermostat readings to SQLite.

## Run

```sh
echo "$(openssl rand -hex 32)" > api_keys.txt   # one key per line; blank lines and # comments ignored
uv run thermostat-backend --api-keys api_keys.txt --db thermostat.db --host 0.0.0.0 --port 8000
```

Keys are read once at startup, so restart the server after you edit the file.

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

## Power-down page

`http://<host>:8000/power-down` is a NiceGUI page for adding and removing scheduled power-downs. Times are entered in the server's local time zone. Power-downs that have ended stay listed until the next `GET /schedule` deletes them. The page has no login, so anyone who can reach the server can change the schedule.

## Database

- `readings(id, time, output_disabled)`: one row per publish.
- `zone_readings(reading_id, time, name, temperature, setpoint, output)`: one row per zone.
- `power_down(id, start_time, end_time)`: planned power-downs, indexed on `start_time`. Managed from the power-down page.

`time` is stored as text exactly as the board sent it, with its offset. Text order is not time order across a clock change, so convert to UTC when sorting or comparing: `ORDER BY unixepoch(time)`.

## Tests

```sh
uv run pytest
```
