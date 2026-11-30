#!/usr/bin/env python3
"""Read fixture state without modifying the running daemons' databases."""

import json
import sqlite3
import sys


def database(path):
    assert path.endswith("/archon.db"), "expected the fixture's Archon database"
    connection = sqlite3.connect(f"file:{path}?mode=ro", uri=True, timeout=5)
    connection.execute("PRAGMA query_only = ON")
    return connection


def stage(path, agent, expected=None):
    assert agent.startswith("agt_"), "expected an Aether agent ID"
    with database(path) as connection:
        rows = connection.execute(
            "SELECT id, attempt, terminal, state FROM stage_runs WHERE aether_agent = ?",
            (agent,),
        ).fetchall()
    assert len(rows) == 1, f"expected one stage attempt for {agent}, got {rows}"
    stage_id, attempt, terminal, state = rows[0]
    identity = json.dumps([stage_id, attempt], separators=(",", ":"))
    if expected is None:
        assert terminal == 0, f"stage is already terminal: {state}"
        print(identity)
    else:
        assert identity == expected, f"stage attempt changed: {identity} != {expected}"
        assert terminal == 1 and state == "completed", f"stage did not succeed: {state}"


def orchestrator(path, previous, version):
    with open(path, encoding="utf-8") as stream:
        data = json.load(stream)
    assert isinstance(data, dict), "orchestrator status is not an object"
    assert data.get("agent"), "orchestrator has no agent"
    assert data.get("generation", 0) > int(previous), "generation did not advance"
    if version:
        assert (data.get("freshness") or {}).get("created_by") == version, "wrong creator"


def aether(path, version):
    with open(path, encoding="utf-8") as stream:
        data = json.load(stream)
    link = data["aether"]
    assert link["state"] == "connected", f"Aether is {link['state']}"
    assert link["daemon_version"] == version, f"Aether version is {link['daemon_version']}"


def briefing(path, generation, item):
    with database(path) as connection:
        row = connection.execute(
            "SELECT value FROM kv WHERE key = 'orchestrator_briefing'"
        ).fetchone()
    assert row is not None, "no recorded orchestrator briefing"
    saved = json.loads(row[0])
    assert saved["generation"] == int(generation), "briefing belongs to another generation"
    events = saved["payload"]["events"]
    assert any(e.get("type") == "orchestrator_briefing" and item in e.get("text", "") for e in events), "briefing omits the running item"


def feed(path, checkpoint):
    with open(checkpoint, encoding="utf-8") as stream:
        update = json.load(stream)["progress"]
    assert update["phase"] == "done" and update["error"] is None, update["phase"]
    expected = update["lines"]
    assert len(expected) >= 8, expected
    with database(path) as connection:
        rows = connection.execute("SELECT data FROM feed ORDER BY seq").fetchall()
    entries = [json.loads(row[0]).get("entry", {}) for row in rows]
    reported = [entry.get("text") for entry in entries if entry.get("entry") == "system"]
    assert [text for text in reported if text in expected] == expected, "update progress was lost, duplicated or reordered"


def main():
    command, *args = sys.argv[1:]
    if command == "stage":
        stage(*args)
    elif command == "finished":
        stage(*args)
    elif command == "orchestrator":
        orchestrator(*args)
    elif command == "aether":
        aether(*args)
    elif command == "briefing":
        briefing(*args)
    elif command == "feed":
        feed(*args)
    else:
        raise ValueError(f"unknown state query: {command}")


if __name__ == "__main__":
    main()
