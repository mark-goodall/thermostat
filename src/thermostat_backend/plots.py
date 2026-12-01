"""Matplotlib plots of zone history, drawn onto NiceGUI's ui.matplotlib figures."""

import math
from collections import defaultdict
from datetime import datetime, timedelta

import matplotlib.dates as mdates
from matplotlib.figure import Figure

PUBLISH_INTERVAL = timedelta(minutes=1)  # how often the board publishes
DOWNSAMPLE = 5  # plot every 5th reading, to keep the SVG small
PLOT_INTERVAL = DOWNSAMPLE * PUBLISH_INTERVAL  # spacing of plotted points
MAX_GAP = 2 * PLOT_INTERVAL  # plotted points further apart than this are not joined up
ZONE_ORDER = ["upstairs"]  # zones plotted first, in this order (case-insensitive); the rest follow by name


def zone_sort_key(name: str) -> tuple[int, str]:
    folded = name.casefold()
    first = [zone.casefold() for zone in ZONE_ORDER]
    return (first.index(folded) if folded in first else len(first), folded)


def group_by_zone(
    rows: list[tuple[str, str, float, float, bool]],
) -> dict[str, tuple[list[datetime], list[float], list[float], list[bool]]]:
    """Split (time, name, temperature, setpoint, output) rows into per-zone series, ordered by zone_sort_key.
    Times are converted to server local time."""
    zones: dict[str, tuple[list, list, list, list]] = defaultdict(lambda: ([], [], [], []))
    for time, name, temperature, setpoint, output in rows:
        times, temperatures, setpoints, outputs = zones[name]
        times.append(datetime.fromisoformat(time).astimezone())
        temperatures.append(temperature)
        setpoints.append(setpoint)
        outputs.append(output)
    return {name: zones[name] for name in sorted(zones, key=zone_sort_key)}


def break_gaps(times: list[datetime], *series: list[float]) -> tuple[list[datetime], ...]:
    """Where points are more than MAX_GAP apart, hold the last values for one plot interval and then
    insert NaN, so lines and shading stop instead of bridging the time the board was offline."""
    out_times: list[datetime] = []
    out_series: list[list[float]] = [[] for _ in series]
    for i, t in enumerate(times):
        if i and t - times[i - 1] > MAX_GAP:
            out_times.append(times[i - 1] + PLOT_INTERVAL)
            for out in out_series:
                out.append(math.nan)
        out_times.append(t)
        for out, values in zip(out_series, series):
            out.append(values[i])
    return out_times, *out_series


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
) -> None:
    """Draw every DOWNSAMPLE-th reading's temperature and setpoint against time on `fig`, with the output
    state shaded on a secondary axis. The most recent reading is always included, so the plot reaches it."""
    keep = list(range(0, len(times), DOWNSAMPLE))
    if times and keep[-1] != len(times) - 1:
        keep.append(len(times) - 1)
    times, temperatures, setpoints, output_levels = break_gaps(
        [times[i] for i in keep],
        [temperatures[i] for i in keep],
        [setpoints[i] for i in keep],
        [float(outputs[i]) for i in keep],
    )
    ax = fig.add_subplot()

    # Output on a twin axis drawn behind the temperatures, as a filled step (on/off held until the next reading).
    ax_out = ax.twinx()
    ax.set_zorder(ax_out.get_zorder() + 1)
    ax.patch.set_visible(False)
    ax_out.fill_between(times, output_levels, step="post", color="tab:orange", alpha=0.25, linewidth=0, label="Output")
    ax_out.set_ylim(0, 1.05)
    ax_out.set_yticks([0, 1], ["off", "on"])
    ax_out.set_ylabel("Output")

    ax.plot(times, temperatures, color="tab:blue", linewidth=1.2, label="Temperature")
    ax.step(times, setpoints, where="post", color="tab:red", linewidth=1, linestyle="--", label="Setpoint")
    ax.set_ylabel("°C")
    ax.grid(True, alpha=0.3)

    tz = start.tzinfo
    ax.set_xlim(start, end)
    ax.xaxis.set_major_locator(mdates.DayLocator(tz=tz))
    ax.xaxis.set_major_formatter(mdates.DateFormatter("%a %d %b", tz=tz))
    ax.xaxis.set_minor_locator(mdates.HourLocator(byhour=[6, 12, 18], tz=tz))

    fig.suptitle(name, x=0.01, ha="left", fontsize="large")
    handles = ax.get_legend_handles_labels()[0] + ax_out.get_legend_handles_labels()[0]
    fig.legend(handles=handles, loc="outside upper right", fontsize="small", ncols=3, frameon=False)
