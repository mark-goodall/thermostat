import argparse
from pathlib import Path

import uvicorn

from thermostat_backend.app import create_app
from thermostat_backend.auth import ApiKeys, Users
from thermostat_backend.db import SchemaVersionError
from thermostat_backend.pages import setup_pages


def main() -> None:
    parser = argparse.ArgumentParser(description="Thermostat backend server")
    parser.add_argument(
        "--api-keys",
        type=Path,
        required=True,
        help="text file with one API key per line (blank lines and # comments ignored); new keys are appended",
    )
    parser.add_argument(
        "--users",
        type=Path,
        required=True,
        help="text file of username:salted-hash lines for the web pages; create it with thermostat-add-user",
    )
    parser.add_argument("--db", type=Path, default=Path("thermostat.db"), help="SQLite database path")
    parser.add_argument("--host", default="0.0.0.0")
    parser.add_argument("--port", type=int, default=8000)
    args = parser.parse_args()

    for path in (args.api_keys, args.users):
        if not path.is_file():
            parser.error(f"{path} does not exist")
    api_keys = ApiKeys(args.api_keys)
    users = Users(args.users)
    if not users.names():
        parser.error(f"no users in {args.users}; add one with: thermostat-add-user {args.users} <username>")

    try:
        app = create_app(api_keys, args.db)
    except SchemaVersionError as e:
        parser.exit(1, f"thermostat-backend: error: {e}\n")
    setup_pages(app, app.state.db, users, api_keys)
    uvicorn.run(app, host=args.host, port=args.port)
