"""Matplotlib plots of zone history, drawn onto NiceGUI's ui.matplotlib figures."""

import bisect
import math
from collections import defaultdict
from datetime import datetime, timedelta

import matplotlib.dates as mdates
from matplotlib.figure import Figure

PUBLISH_INTERVAL = timedelta(minutes=1)  # how often the board publishes
GAP_FACTOR = 2  # plotted points more than this many plot intervals apart are not joined up
TEMPERATURE_RANGE = (10.0, 35.0)  # °C, fixed on every plot so they can be compared at a glance
ZONE_ORDER = ["upstairs"]  # zones plotted first, in this order (case-insensitive); the rest follow by name


def zone_sort_key(name: str) -> tuple[int, str]:
    folded = name.casefold()
    first = [zone.casefold() for zone in ZONE_ORDER]
    return (first.index(folded) if folded in first else len(first), folded)


type ZoneSeries = tuple[list[datetime], list[float], list[float], list[bool]]
"""One zone's (times, temperatures, setpoints, outputs), oldest first."""


def group_by_zone(rows: list[tuple[str, str, float, float, bool]]) -> dict[str, ZoneSeries]:
    """Split (time, name, temperature, setpoint, output) rows into per-zone series, ordered by zone_sort_key.
    Times are converted to server local time."""
    zones: dict[str, ZoneSeries] = defaultdict(lambda: ([], [], [], []))
    for time, name, temperature, setpoint, output in rows:
        times, temperatures, setpoints, outputs = zones[name]
        times.append(datetime.fromisoformat(time).astimezone())
        temperatures.append(temperature)
        setpoints.append(setpoint)
        outputs.append(output)
    return {name: zones[name] for name in sorted(zones, key=zone_sort_key)}


def since(series: ZoneSeries, start: datetime) -> ZoneSeries:
    """The part of a zone's series (oldest first) after `start`."""
    times, temperatures, setpoints, outputs = series
    first = bisect.bisect_right(times, start)
    return times[first:], temperatures[first:], setpoints[first:], outputs[first:]


def break_gaps(
    times: list[datetime], *series: list[float], interval: timedelta
) -> tuple[list[datetime], list[list[float]]]:
    """Where points `interval` apart are more than GAP_FACTOR intervals apart, hold the last values for one
    interval and then insert NaN, so lines and shading stop instead of bridging the time the board was offline.
    Returns the new times and the new value series, in the order given."""
    out_times: list[datetime] = []
    out_series: list[list[float]] = [[] for _ in series]
    for i, t in enumerate(times):
        if i and t - times[i - 1] > GAP_FACTOR * interval:
            out_times.append(times[i - 1] + interval)
            for out in out_series:
                out.append(math.nan)
        out_times.append(t)
        for out, values in zip(out_series, series, strict=True):
            out.append(values[i])
    return out_times, out_series


FIGURE_KWARGS = {"figsize": (10, 3.4), "layout": "constrained"}


def draw_zone(
    fig: Figure,
    name: str,
    times: list[datetime],
    temperatures: list[float],
    setpoints: list[float],
    outputs: list[bool],
    start: datetime,
    end: datetime,
    step: int,
) -> None:
    """Draw every `step`-th reading's temperature and setpoint against time on `fig`, with the output
    state shaded on a secondary axis. The most recent reading is always included, so the plot reaches it."""
    keep = list(range(0, len(times), step))
    if times and keep[-1] != len(times) - 1:
        keep.append(len(times) - 1)
    plot_times, (plot_temperatures, plot_setpoints, output_levels) = break_gaps(
        [times[i] for i in keep],
        [temperatures[i] for i in keep],
        [setpoints[i] for i in keep],
        [float(outputs[i]) for i in keep],
        interval=step * PUBLISH_INTERVAL,
    )
    # Matplotlib date numbers: what it converts datetimes to internally, and what its type stubs expect.
    x = mdates.date2num(plot_times)
    ax = fig.add_subplot()

    # Output on a twin axis drawn behind the temperatures, as a filled step (on/off held until the next reading).
    ax_out = ax.twinx()
    ax.set_zorder(ax_out.get_zorder() + 1)
    ax.patch.set_visible(False)
    ax_out.fill_between(x, output_levels, step="post", color="tab:orange", alpha=0.25, linewidth=0, label="Output")
    ax_out.set_ylim(0, 1.05)
    ax_out.set_yticks([0, 1], ["off", "on"])
    ax_out.set_ylabel("Output")

    ax.plot(x, plot_temperatures, color="tab:blue", linewidth=1.2, label="Temperature")
    ax.step(x, plot_setpoints, where="post", color="tab:red", linewidth=1, linestyle="--", label="Setpoint")
    ax.set_ylabel("°C")
    ax.set_ylim(*TEMPERATURE_RANGE)
    ax.grid(True, alpha=0.3)

    tz = start.tzinfo
    ax.set_xlim(mdates.date2num(start), mdates.date2num(end))
    if end - start > timedelta(days=2):
        ax.xaxis.set_major_locator(mdates.DayLocator(tz=tz))
        ax.xaxis.set_major_formatter(mdates.DateFormatter("%a %d %b", tz=tz))
        ax.xaxis.set_minor_locator(mdates.HourLocator(byhour=[6, 12, 18], tz=tz))
    else:
        # Every 3 hours, with the date shown at midnight.
        locator = mdates.HourLocator(byhour=range(0, 24, 3), tz=tz)
        formatter = mdates.ConciseDateFormatter(locator, tz=tz)
        formatter.zero_formats[3] = "%a %d %b"  # midnight tick
        formatter.offset_formats = [""] * len(formatter.offset_formats)  # no date below the axis
        ax.xaxis.set_major_locator(locator)
        ax.xaxis.set_major_formatter(formatter)
        ax.xaxis.set_minor_locator(mdates.HourLocator(tz=tz))

    fig.suptitle(name, x=0.01, ha="left", fontsize="large")
    handles = ax.get_legend_handles_labels()[0] + ax_out.get_legend_handles_labels()[0]
    fig.legend(handles=handles, loc="outside upper right", fontsize="small", ncols=3, frameon=False)
