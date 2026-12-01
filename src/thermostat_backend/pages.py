"""NiceGUI pages, mounted on the FastAPI app."""

from datetime import UTC, datetime

from fastapi import FastAPI
from nicegui import ui

from thermostat_backend.db import Database

DISPLAY_FORMAT = "%a %d %b %Y %H:%M"


def parse_local(value: str | None) -> datetime | None:
    """Parse a datetime-local input ("YYYY-MM-DDTHH:MM") as server local time, with its offset."""
    if not value:
        return None
    try:
        return datetime.fromisoformat(value).astimezone()
    except ValueError:
        return None


def setup_pages(app: FastAPI, db: Database) -> None:
    @ui.page("/power-down", title="Power-down schedule")
    def power_down_page() -> None:
        @ui.refreshable
        def schedule_list() -> None:
            rows = db.power_downs()
            if not rows:
                ui.label("No power-downs scheduled.").classes("text-gray-500")
                return
            with ui.column().classes("gap-1"):
                for power_down_id, start, end in rows:
                    start_local = datetime.fromisoformat(start).astimezone()
                    end_local = datetime.fromisoformat(end).astimezone()
                    with ui.row().classes("items-center"):
                        ui.label(f"{start_local:{DISPLAY_FORMAT}}  →  {end_local:{DISPLAY_FORMAT}}").classes(
                            "font-mono"
                        )
                        ui.button(icon="delete", on_click=lambda i=power_down_id: remove(i)).props(
                            "flat dense round color=negative"
                        ).tooltip("Remove")

        def add() -> None:
            start = parse_local(start_input.value)
            end = parse_local(end_input.value)
            if start is None or end is None:
                ui.notify("Enter both a start and an end time", type="warning")
                return
            if end <= start:
                ui.notify("End must be after start", type="warning")
                return
            if end <= datetime.now(UTC):
                ui.notify("That power-down has already ended", type="warning")
                return
            db.add_power_down(start, end)
            start_input.value = end_input.value = ""
            schedule_list.refresh()

        def remove(power_down_id: int) -> None:
            db.delete_power_down(power_down_id)
            schedule_list.refresh()

        tz_name = datetime.now().astimezone().tzname()
        with ui.column().classes("w-full max-w-2xl mx-auto p-4 gap-4"):
            ui.label("Power-down schedule").classes("text-2xl")
            with ui.card().classes("w-full"):
                ui.label(f"Add power-down (server local time, now {tz_name})").classes("text-lg")
                with ui.row().classes("items-end"):
                    start_input = ui.input("Start").props("type=datetime-local stack-label")
                    end_input = ui.input("End").props("type=datetime-local stack-label")
                    ui.button("Add", icon="add", on_click=add)
            with ui.card().classes("w-full"):
                ui.label("Scheduled").classes("text-lg")
                schedule_list()

    ui.run_with(app, title="Thermostat", show_welcome_message=False)
