#!/usr/bin/python3
"""Latency of a wallpaper change on one output, measured through the manager.

Runs this build's manager as its own unit on a headless KWin with one output
(`manager_unit.Unit`), shows a series of projects on that output one after
another and reads, for every change, its `manager-latency` record
(`hello`, `ready`, `first_present`: milliseconds from request intake) and the
`load-trace` marks of the display worker it started (`WLR_LOAD_TRACE=1`,
milliseconds from the worker's `main`).

Scenarios on PROJECT... (each change goes to a project other than the shown one):
  single  A→B→A→B…: two wallpapers alternate, the classic change.
  cycle   P1→P2→…→Pn→P1…: a handful of wallpapers switched many times,
          as with one wallpaper per workspace.

The first change (cold start of the first wallpaper) is not counted. Each change
waits for its record with `first_present`, then `--settle` seconds so the
previous wallpaper has retired before the next request.

Each row names the `origin` of its worker: `launch` (started for the change) or
`spare` (the manager's spare process, adopted; it appears after a change has
replaced a wallpaper and lives for the switching window, so a `--settle` above
that window measures changes without it). A spare's load-trace marks count from
its own start; `worker.spare-assigned` is its adoption. The summary also gives
the medians of each origin apart (`by_origin`).

The installed service, its Store and the user's compositor are never touched.
"""
import argparse
import json
import os
from pathlib import Path
import statistics
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
import manager_unit  # noqa: E402
from manager_unit import require, run  # noqa: E402

OUTPUT = "Virtual-0"
LATENCY = "manager-latency "
TRACE = "load-trace "
MARKS = ("hello", "ready", "first_present")


def parse_journal(lines):
    """`change` records of the journal in order, each with the worker load-trace marks
    printed since the previous record: [{"latency": record, "trace": {mark: ms}}].

    Changes are serial, so trace lines between two records belong to the worker
    the later record started."""
    changes = []
    trace = {}
    for line in lines:
        text = line.strip()
        if text.startswith(TRACE):
            entry = json.loads(text[len(TRACE):])
            if "mark" in entry:
                trace[entry["mark"]] = entry["t_ms"]
        elif text.startswith(LATENCY):
            record = json.loads(text[len(LATENCY):])
            if record.get("kind") == "change" and record.get("workers"):
                changes.append({"latency": record, "trace": trace})
            trace = {}
    return changes


def change_row(change):
    """One change: manager marks of the new worker plus its load-trace marks."""
    worker = change["latency"]["workers"][-1]
    row = {mark: worker.get(mark) for mark in MARKS}
    row["spawn_return"] = worker.get("spawn_return")
    row["origin"] = worker.get("origin")
    row.update({f"worker.{name}": value for name, value in change["trace"].items()})
    return row


def medians(rows):
    """Median and maximum of every numeric column across `rows`."""
    keys = sorted({key for row in rows for key, value in row.items()
                   if isinstance(value, (int, float))})
    result = {}
    for key in keys:
        values = [row[key] for row in rows if row.get(key) is not None]
        result[key] = {"median": round(statistics.median(values), 1),
                       "max": round(max(values), 1), "n": len(values)}
    return result


def summary(rows):
    """`medians` of all rows, and of the rows of each worker origin apart: a
    spare's worker marks count from its own start, a launch's from the change."""
    result = medians(rows)
    origins = sorted({row.get("origin") or "unknown" for row in rows})
    result["by_origin"] = {origin: medians([row for row in rows
                                            if (row.get("origin") or "unknown") == origin])
                           for origin in origins}
    return result


def sequence(scenario, projects, changes):
    """Projects to show: the first is the cold start, then `changes` changes."""
    if scenario == "single":
        require(len(projects) == 2, "single takes exactly two projects")
    else:
        require(len(projects) >= 3, "cycle takes three or more projects")
    return [projects[index % len(projects)] for index in range(changes + 1)]


def settings_text(assets):
    """The settings file before the first start: the assets are of the library, not of a change."""
    # A JSON string is a TOML string.
    return f"[library]\nengine_assets = {json.dumps(str(assets))}\n"


def presented(changes, index):
    """Whether change `index` has its record with the new worker's first present.
    The record is written once: without a first present the change failed."""
    if len(changes) <= index:
        return False
    record = changes[index]["latency"]
    require(record["workers"][-1].get("first_present") is not None,
            f"change {index} has no first present: outcome {record.get('outcome')}, "
            f"code {record.get('code')}")
    return True


def journal_lines(unit):
    return run("journalctl", "--user", "--no-pager", "-o", "cat", "--since",
               f"@{unit.began - 1:.0f}", "-u", unit.name, check=False).stdout.splitlines()


def main():
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    manager_unit.add_arguments(parser)
    parser.add_argument("--scenario", choices=("single", "cycle"), required=True)
    parser.add_argument("--changes", type=int, default=12)
    parser.add_argument("--assets", help="shared Wallpaper Engine assets directory")
    parser.add_argument("--size", default="3840x2160")
    parser.add_argument("--fps", type=int, default=30)
    parser.add_argument("--settle", type=float, default=2.0)
    parser.add_argument("projects", nargs="+")
    options = parser.parse_args()
    width, height = (int(value) for value in options.size.split("x"))
    projects = [Path(project).resolve() for project in options.projects]
    options.project = str(projects[0])
    order = sequence(options.scenario, projects, options.changes)

    with manager_unit.Unit(options, f"wlr-swap-latency-{os.getpid()}", outputs=1,
                           size=(width, height)) as unit:
        unit.environment["WLR_LOAD_TRACE"] = "1"
        if options.assets:
            unit.settings.parent.mkdir(mode=0o700)
            unit.settings.write_text(settings_text(Path(options.assets).resolve()))
        unit.start()
        for index, project in enumerate(order):
            unit.change(manager_unit.showing(project, [OUTPUT], options.fps))
            manager_unit.wait(lambda: presented(parse_journal(journal_lines(unit)), index),
                              options.active_timeout, f"first present of change {index}",
                              interval=0.05)
            time.sleep(options.settle)
        changes = parse_journal(journal_lines(unit))
        rows = [change_row(change) for change in changes[1:]]
        unit.report.update({"scenario": options.scenario, "size": options.size,
                            "projects": [str(project) for project in projects],
                            "cold": change_row(changes[0]), "changes": rows,
                            "summary": summary(rows)})
        print(json.dumps(unit.report["summary"], indent=2))


if __name__ == "__main__":
    main()
