from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Annotated

from fastapi import Depends, FastAPI, HTTPException, status
from fastapi.security import HTTPAuthorizationCredentials, HTTPBearer
from pydantic import AwareDatetime, BaseModel

from thermostat_backend.auth import ApiKeys
from thermostat_backend.db import Database


class Zone(BaseModel):
    name: str
    temperature: float
    setpoint: float
    humidity: float | None = None  # % RH; null or absent if the sensor doesn't report it (firmware before 0.8.1)
    output: bool


class Publish(BaseModel):
    time: AwareDatetime  # board's local time; a missing UTC offset is rejected
    zones: list[Zone]
    output_disabled: bool


class PowerDown(BaseModel):
    start: str
    end: str


SCHEDULE_WINDOW = timedelta(days=3)
SCHEDULE_MAX_ENTRIES = 4


def create_app(api_keys: ApiKeys, db_path: Path) -> FastAPI:
    app = FastAPI(title="Thermostat backend")
    db = Database(db_path)
    app.state.db = db
    bearer = HTTPBearer(auto_error=False)

    def require_api_key(
        credentials: Annotated[HTTPAuthorizationCredentials | None, Depends(bearer)],
    ) -> None:
        if not api_keys.is_valid(credentials.credentials if credentials else ""):
            raise HTTPException(
                status_code=status.HTTP_401_UNAUTHORIZED,
                detail="Invalid or missing API key",
                headers={"WWW-Authenticate": "Bearer"},
            )

    @app.post("/publish", status_code=status.HTTP_201_CREATED, dependencies=[Depends(require_api_key)])
    def publish(body: Publish) -> dict[str, int]:
        reading_id = db.record(
            body.time,
            body.output_disabled,
            [(z.name, z.temperature, z.setpoint, z.humidity, z.output) for z in body.zones],
        )
        return {"id": reading_id}

    @app.get("/schedule", dependencies=[Depends(require_api_key)])
    def schedule() -> list[PowerDown]:
        now = datetime.now(UTC)
        db.prune_power_downs(now)
        rows = db.power_downs_between(now, now + SCHEDULE_WINDOW, SCHEDULE_MAX_ENTRIES)
        return [PowerDown(start=start, end=end) for start, end in rows]

    return app
