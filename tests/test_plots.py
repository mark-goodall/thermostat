import math
from datetime import UTC, datetime, timedelta, timezone

import numpy as np
from matplotlib.figure import Figure

from thermostat_backend.db import Database
from thermostat_backend.plots import (
    ZoneSeries,
    break_gaps,
    draw_humidity,
    draw_zone,
    group_by_zone,
    has_humidity,
    on_spans,
    since,
    zone_sort_key,
)

T0 = datetime(2026, 12, 1, 12, 0, tzinfo=UTC)


def series(n: int, **overrides) -> ZoneSeries:
    """n one-minute readings from T0: temperature i, setpoint 18, everything off, no humidity."""
    s = ZoneSeries(
        times=[T0 + timedelta(minutes=i) for i in range(n)],
        temperatures=[float(i) for i in range(n)],
        setpoints=[18.0] * n,
        outputs=[False] * n,
        output_disabled=[False] * n,
        humidities=[None] * n,
    )
    for name, values in overrides.items():
        setattr(s, name, values)
    return s


def test_zone_readings_since_filters_and_orders_across_offsets(tmp_path):
    db = Database(tmp_path / "t.db")
    # Same instant as T0 written as 13:00+01:00, which sorts after 12:01+00:00 as text but is earlier.
    bst = T0.astimezone(timezone(timedelta(hours=1)))
    db.record(T0 - timedelta(days=8), False, [("A", 1.0, 2.0, None, False)])  # too old
    db.record(T0 + timedelta(minutes=1), True, [("A", 3.0, 2.0, 50.0, True)])
    db.record(bst, False, [("B", 4.0, 5.0, None, False), ("A", 2.0, 2.0, 55.0, False)])

    rows = db.zone_readings_since(T0 - timedelta(days=7))
    # (name, temperature, output, output_disabled from the publish, humidity)
    assert [(r[1], r[2], r[4], r[5], r[6]) for r in rows] == [
        ("A", 2.0, False, False, 55.0),
        ("B", 4.0, False, False, None),
        ("A", 3.0, True, True, 50.0),
    ]


def test_group_by_zone_puts_upstairs_first_and_keeps_order():
    rows = [
        (T0.isoformat(), "Upstairs", 17.0, 18.0, False, False, 60.0),
        (T0.isoformat(), "Downstairs", 19.0, 20.0, True, False, None),
        (T0.isoformat(), "Annexe", 19.0, 20.0, True, False, None),
        ((T0 + timedelta(minutes=1)).isoformat(), "Upstairs", 17.1, 18.0, True, True, 61.0),
    ]
    zones = group_by_zone(rows)
    assert list(zones) == ["Upstairs", "Annexe", "Downstairs"]
    z = zones["Upstairs"]
    assert z.temperatures == [17.0, 17.1] and z.setpoints == [18.0, 18.0] and z.outputs == [False, True]
    assert z.output_disabled == [False, True] and z.humidities == [60.0, 61.0]
    assert z.times[1] - z.times[0] == timedelta(minutes=1) and z.times[0].tzinfo is not None
    assert has_humidity(z) and not has_humidity(zones["Downstairs"])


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
    s = series(5)
    s.times = [T0 + timedelta(hours=h) for h in range(5)]
    cut = since(s, T0 + timedelta(hours=2))
    assert cut.times == s.times[3:] and cut.temperatures == [3.0, 4.0]
    assert len(cut.setpoints) == len(cut.outputs) == len(cut.output_disabled) == len(cut.humidities) == 2
    assert since(s, T0 + timedelta(hours=9)).times == []


def plotted_temperatures(n: int, step: int) -> list[float]:
    fig = Figure()
    draw_zone(fig, "Upstairs", series(n), T0, T0 + timedelta(minutes=n), step)
    return np.asarray(fig.axes[0].lines[0].get_ydata()).tolist()


def test_draw_zone_plots_every_nth_reading_plus_latest():
    assert plotted_temperatures(13, 5) == [0.0, 5.0, 10.0, 12.0]
    assert plotted_temperatures(11, 5) == [0.0, 5.0, 10.0]  # latest already included
    assert plotted_temperatures(1, 5) == [0.0]
    assert plotted_temperatures(6, 2) == [0.0, 2.0, 4.0, 5.0]


def test_draw_zone_day_axis_shows_hours():
    s = series(144)
    s.times = [T0 + timedelta(minutes=i) for i in range(0, 1440, 10)]
    fig = Figure()
    draw_zone(fig, "Upstairs", s, T0, T0 + timedelta(days=1), 2)
    fig.canvas.draw()
    labels = [t.get_text() for t in fig.axes[0].get_xticklabels()]
    assert "15:00" in labels and any(label.startswith("Wed 02 Dec") for label in labels)
    assert fig.axes[0].xaxis.get_major_formatter().get_offset() == ""


def test_draw_zone_shades_output_and_output_disabled_on_secondary_axis():
    s = series(12, outputs=[i < 6 for i in range(12)], output_disabled=[i >= 6 for i in range(12)])
    fig = Figure()
    draw_zone(fig, "Upstairs", s, T0, s.times[-1], 1)
    ax, ax_out = fig.axes
    assert ax.get_ylabel() == "°C" and ax_out.get_ylabel() == "Output"
    assert ax.get_ylim() == (10.0, 35.0)
    assert ax.get_shared_x_axes().joined(ax, ax_out)
    assert [t.get_text() for t in fig.legends[0].get_texts()] == [
        "Temperature",
        "Setpoint",
        "Output",
        "Output disabled",
    ]
    output, disabled = ax_out.collections
    assert output.get_label() == "Output" and disabled.get_label() == "Output disabled"
    # Disabled is drawn darker and redder than output.
    out_rgba, dis_rgba = np.asarray(output.get_facecolor())[0], np.asarray(disabled.get_facecolor())[0]
    assert dis_rgba[3] > out_rgba[3] and dis_rgba[0] > dis_rgba[1] + 0.4


def test_on_spans_runs_last_until_the_next_point_that_is_not_on():
    nan = math.nan
    #          on  on  off  on  gap  off  on  on
    x = [0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0]
    levels = [1.0, 1.0, 0.0, 1.0, nan, 0.0, 1.0, 1.0]
    # A run ends at the next point that isn't on (step-post); one still on at the end stops at the last point.
    assert on_spans(x, levels) == [(0.0, 2.0), (3.0, 1.0), (6.0, 1.0)]
    assert on_spans([0.0, 1.0], [0.0, 0.0]) == []
    assert on_spans([], []) == []


def test_temperature_and_humidity_plots_line_up():
    zone_fig, humidity_fig = Figure(), Figure()
    s = series(10, humidities=[50.0] * 10)
    draw_zone(zone_fig, "Upstairs", s, T0, s.times[-1], 1)
    draw_humidity(humidity_fig, {"Upstairs": s}, T0, s.times[-1], 1)
    zone_box, humidity_box = zone_fig.axes[0].get_position(), humidity_fig.axes[0].get_position()
    assert (zone_box.x0, zone_box.x1) == (humidity_box.x0, humidity_box.x1)


def test_draw_humidity_one_line_per_zone_with_humidity():
    humid = series(10, humidities=[50.0 + i for i in range(10)])
    patchy = series(10, humidities=[None if i == 3 else 40.0 for i in range(10)])
    dry = series(10)  # no humidity sensor: left out
    fig = Figure()
    draw_humidity(fig, {"Upstairs": humid, "Downstairs": patchy, "Garage": dry}, T0, T0 + timedelta(minutes=10), 1)
    (ax,) = fig.axes
    assert [line.get_label() for line in ax.lines] == ["Upstairs", "Downstairs"]
    assert ax.get_ylabel() == "% RH" and ax.get_ylim() == (0.0, 100.0)
    assert np.asarray(ax.lines[0].get_ydata()).tolist()[:3] == [50.0, 51.0, 52.0]
    assert math.isnan(np.asarray(ax.lines[1].get_ydata())[3])  # a missing reading is a gap, not 0
    assert [t.get_text() for t in fig.legends[0].get_texts()] == ["Upstairs", "Downstairs"]
