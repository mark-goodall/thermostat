"""NiceGUI pages, mounted on the FastAPI app. Every page except / (history) and /login needs a logged-in user."""

import secrets
from datetime import UTC, datetime, timedelta

from fastapi import FastAPI
from fastapi.responses import RedirectResponse
from nicegui import app as nicegui_app
from nicegui import run, ui

from thermostat_backend.auth import MIN_PASSWORD_LENGTH, ApiKeys, Users
from thermostat_backend.db import Database
from thermostat_backend.plots import FIGURE_KWARGS, draw_humidity, draw_zone, group_by_zone, has_humidity, since

DISPLAY_FORMAT = "%a %d %b %Y %H:%M"
HOME = "/power-down"  # where a login goes by default
# (heading, how far back, plot every n-th reading) for each section of the history page, top to bottom.
HISTORY_VIEWS = [
    ("Last 24 hours", timedelta(days=1), 2),
    ("Last 7 days", timedelta(days=7), 5),
]


def parse_local(value: str | None) -> datetime | None:
    """Parse a datetime-local input ("YYYY-MM-DDTHH:MM") as server local time, with its offset."""
    if not value:
        return None
    try:
        return datetime.fromisoformat(value).astimezone()
    except ValueError:
        return None


def safe_redirect(path: str) -> str:
    """Only allow redirects to a path on this server, never to another site."""
    return path if path.startswith("/") and not path.startswith("//") and "\\" not in path else HOME


def setup_pages(app: FastAPI, db: Database, users: Users, api_keys: ApiKeys) -> None:
    def current_user() -> str | None:
        username = nicegui_app.storage.user.get("username")
        return username if username in users.names() else None

    def login_redirect(path: str) -> RedirectResponse:
        return RedirectResponse(f"/login?redirect_to={path}")

    def logout() -> None:
        nicegui_app.storage.user.clear()
        ui.navigate.to("/login")

    def header(username: str | None) -> None:
        with ui.header().classes("items-center"):
            ui.label("Thermostat").classes("text-lg font-medium")
            ui.link("History", "/").classes("text-white")
            ui.link("Power-down", HOME).classes("text-white")
            ui.link("Users", "/users").classes("text-white")
            ui.space()
            if username:
                ui.label(username)
                ui.button("Log out", icon="logout", on_click=logout).props("flat color=white")
            else:
                ui.button("Log in", icon="login", on_click=lambda: ui.navigate.to("/login")).props("flat color=white")

    @ui.page("/", title="Thermostat history")
    async def history_page() -> None:
        # Public: no login needed.
        header(current_user())
        with ui.column().classes("w-full max-w-5xl mx-auto p-4 gap-4"):
            spinner = ui.spinner(size="lg")
            plots = ui.column().classes("w-full gap-4")
        # Plot after the page has reached the browser, with the query in a thread, so the page appears at once.
        await ui.context.client.connected()
        end = datetime.now().astimezone()
        longest = max(window for _, window, _ in HISTORY_VIEWS)
        zones = await run.io_bound(lambda: group_by_zone(db.zone_readings_since(end - longest)))
        spinner.delete()
        with plots:
            for title, window, step in HISTORY_VIEWS:
                ui.label(title).classes("text-2xl")
                start = end - window
                shown = {name: since(series, start) for name, series in zones.items()}
                shown = {name: series for name, series in shown.items() if series.times}
                if not shown:
                    ui.label("No readings in this period.").classes("text-gray-500")
                    continue
                for name, series in shown.items():
                    with ui.matplotlib(**FIGURE_KWARGS).classes("w-full").figure as fig:
                        draw_zone(fig, name, series, start, end, step)
                # One plot of every zone's humidity, after the zones' own plots.
                if any(has_humidity(series) for series in shown.values()):
                    with ui.matplotlib(**FIGURE_KWARGS).classes("w-full").figure as fig:
                        draw_humidity(fig, shown, start, end, step)
                else:
                    ui.label("No humidity readings in this period.").classes("text-gray-500")

    @ui.page("/login", title="Log in")
    def login_page(redirect_to: str = HOME) -> RedirectResponse | None:
        target = safe_redirect(redirect_to)
        if current_user():
            return RedirectResponse(target)

        def try_login() -> None:
            if users.verify(username.value, password.value):
                nicegui_app.storage.user["username"] = username.value
                ui.navigate.to(target)
            else:
                password.value = ""
                ui.notify("Wrong username or password", type="negative")

        with ui.card().classes("absolute-center w-80"):
            ui.label("Thermostat").classes("text-2xl")
            username = ui.input("Username").classes("w-full").on("keydown.enter", try_login)
            password = ui.input("Password", password=True).classes("w-full").on("keydown.enter", try_login)
            ui.button("Log in", on_click=try_login).classes("w-full")
        return None

    @ui.page(HOME, title="Power-down schedule")
    def power_down_page() -> RedirectResponse | None:
        if not (username := current_user()):
            return login_redirect(HOME)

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

        header(username)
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
        return None

    @ui.page("/users", title="Users and API keys")
    def users_page() -> RedirectResponse | None:
        if not (username := current_user()):
            return login_redirect("/users")

        @ui.refreshable
        def user_list() -> None:
            with ui.column().classes("gap-1"):
                for name in users.names():
                    ui.label(name).classes("font-mono")

        def add_user() -> None:
            if new_password.value != repeat_password.value:
                ui.notify("Passwords don't match", type="warning")
                return
            try:
                users.add(new_username.value.strip(), new_password.value)
            except ValueError as e:
                ui.notify(str(e), type="warning")
                return
            ui.notify(f"Added {new_username.value.strip()}", type="positive")
            new_username.value = new_password.value = repeat_password.value = ""
            user_list.refresh()

        def create_api_key() -> None:
            key = api_keys.create(created_by=username)
            key_count.text = key_count_text()
            with ui.dialog() as dialog, ui.card().classes("w-[36rem] max-w-full"):
                ui.label("New API key").classes("text-lg")
                ui.label("Copy it now: it won't be shown again.")
                ui.input(value=key).props("readonly outlined").classes("w-full font-mono")
                with ui.row():
                    ui.button("Copy", icon="content_copy", on_click=lambda: ui.clipboard.write(key))
                    ui.button("Close", on_click=dialog.close).props("flat")
            dialog.open()

        def key_count_text() -> str:
            return f"{len(api_keys)} API key(s) in {api_keys.path.name}."

        header(username)
        with ui.column().classes("w-full max-w-2xl mx-auto p-4 gap-4"):
            ui.label("Users and API keys").classes("text-2xl")
            with ui.card().classes("w-full"):
                ui.label("Users").classes("text-lg")
                user_list()
            with ui.card().classes("w-full"):
                ui.label("Add user").classes("text-lg")
                new_username = ui.input("Username").classes("w-full")
                new_password = (
                    ui.input("Password", password=True, password_toggle_button=True)
                    .classes("w-full")
                    .props(f'hint="At least {MIN_PASSWORD_LENGTH} characters"')
                )
                repeat_password = ui.input("Repeat password", password=True).classes("w-full")
                ui.button("Add user", icon="person_add", on_click=add_user)
            with ui.card().classes("w-full"):
                ui.label("API keys").classes("text-lg")
                key_count = ui.label(key_count_text())
                ui.button("Create API key", icon="key", on_click=create_api_key)
        return None

    # A new secret each start, so restarting the server logs everyone out.
    ui.run_with(app, title="Thermostat", show_welcome_message=False, storage_secret=secrets.token_hex(32))
