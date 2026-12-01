import argparse
from pathlib import Path

import uvicorn

from thermostat_backend.app import create_app, load_api_keys
from thermostat_backend.pages import setup_pages


def main() -> None:
    parser = argparse.ArgumentParser(description="Thermostat backend server")
    parser.add_argument(
        "--api-keys",
        type=Path,
        required=True,
        help="text file with one API key per line (blank lines and # comments ignored)",
    )
    parser.add_argument("--db", type=Path, default=Path("thermostat.db"), help="SQLite database path")
    parser.add_argument("--host", default="0.0.0.0")
    parser.add_argument("--port", type=int, default=8000)
    args = parser.parse_args()

    keys = load_api_keys(args.api_keys)
    if not keys:
        parser.error(f"no API keys found in {args.api_keys}")

    app = create_app(keys, args.db)
    setup_pages(app, app.state.db)
    uvicorn.run(app, host=args.host, port=args.port)
