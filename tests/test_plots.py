import math
from datetime import UTC, datetime, timedelta, timezone

import numpy as np
from matplotlib.figure import Figure

from thermostat_backend.db import Database
from thermostat_backend.plots import break_gaps, draw_zone, group_by_zone, since, zone_sort_key

T0 = datetime(2026, 12, 1, 12, 0, tzinfo=UTC)


def test_zone_readings_since_filters_and_orders_across_offsets(tmp_path):
    db = Database(tmp_path / "t.db")
    # Same instant as T0 written as 13:00+01:00, which sorts after 12:01+00:00 as text but is earlier.
    bst = T0.astimezone(timezone(timedelta(hours=1)))
    db.record(T0 - timedelta(days=8), False, [("A", 1.0, 2.0, None, False)])  # too old
    db.record(T0 + timedelta(minutes=1), False, [("A", 3.0, 2.0, 50.0, True)])
    db.record(bst, False, [("B", 4.0, 5.0, None, False), ("A", 2.0, 2.0, 55.0, False)])

    rows = db.zone_readings_since(T0 - timedelta(days=7))
    assert [(r[1], r[2], r[4]) for r in rows] == [("A", 2.0, False), ("B", 4.0, False), ("A", 3.0, True)]


def test_group_by_zone_puts_upstairs_first_and_keeps_order():
    rows = [
        ((T0).isoformat(), "Upstairs", 17.0, 18.0, False),
        ((T0).isoformat(), "Downstairs", 19.0, 20.0, True),
        ((T0).isoformat(), "Annexe", 19.0, 20.0, True),
        ((T0 + timedelta(minutes=1)).isoformat(), "Upstairs", 17.1, 18.0, True),
    ]
    zones = group_by_zone(rows)
    assert list(zones) == ["Upstairs", "Annexe", "Downstairs"]
    times, temperatures, setpoints, outputs = zones["Upstairs"]
    assert temperatures == [17.0, 17.1] and setpoints == [18.0, 18.0] and outputs == [False, True]
    assert times[1] - times[0] == timedelta(minutes=1) and times[0].tzinfo is not None


def test_zone_sort_key_ignores_case_and_sorts_rest_by_name():
    names = ["kitchen", "Downstairs", "UPSTAIRS", "annexe"]
    assert sorted(names, key=zone_sort_key) == ["UPSTAIRS", "annexe", "Downstairs", "kitchen"]
    assert sorted(["b", "A"], key=zone_sort_key) == ["A", "b"]  # no Upstairs: just by name


def test_break_gaps_inserts_nan_only_after_long_gaps():
    # Plotted points are 5 minutes apart; up to 10 is joined, more is a gap.
    minutes = [0, 5, 15, 30, 35]
    times = [T0 + timedelta(minutes=m) for m in minutes]
    out_times, (values,) = break_gaps(times, [1.0, 2.0, 3.0, 4.0, 5.0], interval=timedelta(minutes=5))
    assert out_times == times[:3] + [times[2] + timedelta(minutes=5)] + times[3:]
    assert values[:3] == [1.0, 2.0, 3.0] and math.isnan(values[3]) and values[4:] == [4.0, 5.0]


def test_break_gaps_threshold_scales_with_interval():
    # At 2-minute spacing a 5-minute step is a gap (> 4), though at 5-minute spacing it would not be.
    times = [T0, T0 + timedelta(minutes=2), T0 + timedelta(minutes=7)]
    out_times, _ = break_gaps(times, [1.0, 2.0, 3.0], interval=timedelta(minutes=2))
    assert len(out_times) == 4


def test_since_keeps_readings_after_start():
    times = [T0 + timedelta(hours=h) for h in range(5)]
    series = (times, [0.0, 1.0, 2.0, 3.0, 4.0], [18.0] * 5, [False] * 5)
    cut = since(series, T0 + timedelta(hours=2))
    assert cut[0] == times[3:] and cut[1] == [3.0, 4.0] and len(cut[2]) == len(cut[3]) == 2
    assert since(series, T0 + timedelta(hours=9))[0] == []


def plotted_temperatures(n: int, step: int) -> list[float]:
    times = [T0 + timedelta(minutes=i) for i in range(n)]
    fig = Figure()
    end = T0 + timedelta(minutes=n)
    draw_zone(fig, "Upstairs", times, [float(i) for i in range(n)], [18.0] * n, [False] * n, T0, end, step)
    return np.asarray(fig.axes[0].lines[0].get_ydata()).tolist()


def test_draw_zone_plots_every_nth_reading_plus_latest():
    assert plotted_temperatures(13, 5) == [0.0, 5.0, 10.0, 12.0]
    assert plotted_temperatures(11, 5) == [0.0, 5.0, 10.0]  # latest already included
    assert plotted_temperatures(1, 5) == [0.0]
    assert plotted_temperatures(6, 2) == [0.0, 2.0, 4.0, 5.0]


def test_draw_zone_day_axis_shows_hours():
    end = T0 + timedelta(days=1)
    times = [T0 + timedelta(minutes=i) for i in range(0, 1440, 10)]
    fig = Figure()
    n = len(times)
    draw_zone(fig, "Upstairs", times, [17.0] * n, [18.0] * n, [False] * n, T0, end, 2)
    fig.canvas.draw()
    labels = [t.get_text() for t in fig.axes[0].get_xticklabels()]
    assert "15:00" in labels and any(label.startswith("Wed 02 Dec") for label in labels)
    assert fig.axes[0].xaxis.get_major_formatter().get_offset() == ""


def test_draw_zone_has_output_on_secondary_axis():
    times = [T0 + timedelta(minutes=i) for i in range(12)]
    fig = Figure()
    draw_zone(fig, "Upstairs", times, [17.0] * 12, [18.0] * 12, [i % 2 == 0 for i in range(12)], T0, times[-1], 5)
    ax, ax_out = fig.axes
    assert ax.get_ylabel() == "°C" and ax_out.get_ylabel() == "Output"
    assert ax.get_ylim() == (10.0, 35.0)
    assert ax.get_shared_x_axes().joined(ax, ax_out)
    assert [t.get_text() for t in fig.legends[0].get_texts()] == ["Temperature", "Setpoint", "Output"]
