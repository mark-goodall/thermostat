"""Matplotlib plots of zone history, drawn onto NiceGUI's ui.matplotlib figures."""

import bisect
import math
from collections.abc import Sequence
from dataclasses import dataclass, field
from datetime import datetime, timedelta

import matplotlib.dates as mdates
from matplotlib.axes import Axes
from matplotlib.figure import Figure

PUBLISH_INTERVAL = timedelta(minutes=1)  # how often the board publishes
GAP_FACTOR = 2  # plotted points more than this many plot intervals apart are not joined up
TEMPERATURE_RANGE = (10.0, 35.0)  # °C, fixed on every plot so they can be compared at a glance
HUMIDITY_RANGE = (0.0, 100.0)  # % RH
ZONE_ORDER = ["upstairs"]  # zones plotted first, in this order (case-insensitive); the rest follow by name


def zone_sort_key(name: str) -> tuple[int, str]:
    folded = name.casefold()
    first = [zone.casefold() for zone in ZONE_ORDER]
    return (first.index(folded) if folded in first else len(first), folded)


@dataclass
class ZoneSeries:
    """One zone's readings, oldest first; all lists are the same length."""

    times: list[datetime] = field(default_factory=list)
    temperatures: list[float] = field(default_factory=list)
    setpoints: list[float] = field(default_factory=list)
    outputs: list[bool] = field(default_factory=list)
    output_disabled: list[bool] = field(default_factory=list)  # the board's, at that reading
    humidities: list[float | None] = field(default_factory=list)

    def select(self, indices: list[int] | range) -> ZoneSeries:
        return ZoneSeries(*([values[i] for i in indices] for values in self._lists()))

    def _lists(self) -> tuple[list, ...]:
        return (self.times, self.temperatures, self.setpoints, self.outputs, self.output_disabled, self.humidities)


def group_by_zone(rows: Sequence[tuple[str, str, float, float, bool, bool, float | None]]) -> dict[str, ZoneSeries]:
    """Split (time, name, temperature, setpoint, output, output_disabled, humidity) rows into per-zone
    series, ordered by zone_sort_key. Times are converted to server local time."""
    zones: dict[str, ZoneSeries] = {}
    for time, name, temperature, setpoint, output, output_disabled, humidity in rows:
        z = zones.setdefault(name, ZoneSeries())
        z.times.append(datetime.fromisoformat(time).astimezone())
        z.temperatures.append(temperature)
        z.setpoints.append(setpoint)
        z.outputs.append(output)
        z.output_disabled.append(output_disabled)
        z.humidities.append(humidity)
    return {name: zones[name] for name in sorted(zones, key=zone_sort_key)}


def since(series: ZoneSeries, start: datetime) -> ZoneSeries:
    """The part of a zone's series after `start`."""
    return series.select(range(bisect.bisect_right(series.times, start), len(series.times)))


def sample(series: ZoneSeries, step: int) -> ZoneSeries:
    """Every `step`-th reading, plus the most recent one so the plot reaches it."""
    keep = list(range(0, len(series.times), step))
    if series.times and keep[-1] != len(series.times) - 1:
        keep.append(len(series.times) - 1)
    return series.select(keep)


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


FIGURE_KWARGS = {"figsize": (10, 3.4)}
# Every plot's axes sit in the same place (left, bottom, width, height as fractions of the figure), so the
# time axes of plots stacked on the page line up, whether or not a plot has the right-hand output axis.
PLOT_RECT = (0.065, 0.11, 0.865, 0.77)


def add_plot(fig: Figure, title: str) -> Axes:
    fig.suptitle(title, x=0.01, y=0.98, ha="left", fontsize="large")
    return fig.add_axes(PLOT_RECT)


def add_legend(fig: Figure, handles: list) -> None:
    right = PLOT_RECT[0] + PLOT_RECT[2]
    fig.legend(
        handles=handles, loc="upper right", bbox_to_anchor=(right, 1.0), fontsize="small", ncols=4, frameon=False
    )


def on_spans(x: Sequence[float], levels: Sequence[float]) -> list[tuple[float, float]]:
    """(start, width) of each run of 1s in a step-post series: a run lasts until the next point that isn't
    1 (0, or NaN at a gap). One rectangle per run keeps the SVG far smaller than a filled outline that
    follows every reading."""
    spans = []
    start = None
    for xi, level in zip(x, levels, strict=True):
        if level == 1.0 and start is None:
            start = xi
        elif level != 1.0 and start is not None:
            spans.append((start, xi - start))
            start = None
    if start is not None:
        spans.append((start, x[-1] - start))
    return spans


def draw_zone(fig: Figure, name: str, series: ZoneSeries, start: datetime, end: datetime, step: int) -> None:
    """Draw every `step`-th reading's temperature and setpoint against time on `fig`, with the output and
    output-disabled states shaded on a secondary axis. The most recent reading is always included."""
    s = sample(series, step)
    plot_times, (temperatures, setpoints, output_levels, disabled_levels) = break_gaps(
        s.times,
        s.temperatures,
        s.setpoints,
        [float(o) for o in s.outputs],
        [float(d) for d in s.output_disabled],
        interval=step * PUBLISH_INTERVAL,
    )
    # Matplotlib date numbers: what it converts datetimes to internally, and what its type stubs expect.
    x = mdates.date2num(plot_times)
    ax = add_plot(fig, name)

    # Output states on a twin axis drawn behind the temperatures, shaded while on (held until the next reading).
    ax_out = ax.twinx()
    ax.set_zorder(ax_out.get_zorder() + 1)
    ax.patch.set_visible(False)
    ax_out.broken_barh(on_spans(x, output_levels), (0, 1), linewidth=0, color="tab:orange", alpha=0.25, label="Output")
    # Same shading as the output, darker and redder.
    ax_out.broken_barh(
        on_spans(x, disabled_levels), (0, 1), linewidth=0, color="firebrick", alpha=0.35, label="Output disabled"
    )
    ax_out.set_ylim(0, 1.05)
    ax_out.set_yticks([0, 1], ["off", "on"])
    ax_out.set_ylabel("Output")

    ax.plot(x, temperatures, color="tab:blue", linewidth=1.2, label="Temperature")
    ax.step(x, setpoints, where="post", color="tab:red", linewidth=1, linestyle="--", label="Setpoint")
    ax.set_ylabel("°C")
    ax.set_ylim(*TEMPERATURE_RANGE)
    ax.grid(True, alpha=0.3)
    format_time_axis(ax, start, end)
    add_legend(fig, ax.get_legend_handles_labels()[0] + ax_out.get_legend_handles_labels()[0])


def has_humidity(series: ZoneSeries) -> bool:
    return any(h is not None for h in series.humidities)


def draw_humidity(fig: Figure, zones: dict[str, ZoneSeries], start: datetime, end: datetime, step: int) -> None:
    """Every zone's humidity (every `step`-th reading, plus the latest) on one plot, one line per zone.
    Zones without any humidity readings are left out."""
    ax = add_plot(fig, "Humidity")
    for name, series in zones.items():
        if not has_humidity(series):
            continue
        s = sample(series, step)
        plot_times, (humidities,) = break_gaps(
            s.times, [math.nan if h is None else h for h in s.humidities], interval=step * PUBLISH_INTERVAL
        )
        ax.plot(mdates.date2num(plot_times), humidities, linewidth=1.2, label=name)
    ax.set_ylabel("% RH")
    ax.set_ylim(*HUMIDITY_RANGE)
    ax.grid(True, alpha=0.3)
    format_time_axis(ax, start, end)
    add_legend(fig, ax.get_legend_handles_labels()[0])


def format_time_axis(ax: Axes, start: datetime, end: datetime) -> None:
    """Fix the x axis to start..end, labelled by day for long spans and every 3 hours for short ones."""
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
