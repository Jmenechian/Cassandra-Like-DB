"""End to end test: a 3 node cluster driven by the official DataStax Python driver.

Run from the repository root after `cargo build --bin server`:

    pip install cassandra-driver
    python tests/integration/test_cassandra_driver.py

Nodes listen on 127.0.0.2, 127.0.0.3 and 127.0.0.4 (all loopback on Linux).
"""

import datetime
import os
import shutil
import subprocess
import sys
import tempfile
import time
import uuid

from cassandra import ConsistencyLevel, InvalidRequest, Unavailable
from cassandra.cluster import EXEC_PROFILE_DEFAULT, Cluster, ExecutionProfile, NoHostAvailable
from cassandra.policies import WhiteListRoundRobinPolicy
from cassandra.query import BatchStatement, SimpleStatement

IPS = ["127.0.0.2", "127.0.0.3", "127.0.0.4"]
BINARY = os.environ.get("SERVER_BIN", "target/debug/server")
WORKDIR = tempfile.mkdtemp(prefix="rustic-cluster-")
nodes = {}


def start(ip):
    log = open(os.path.join(WORKDIR, f"{ip}.log"), "a")
    env = dict(os.environ, NODE_SEEDS=",".join(IPS), NATIVE_DATA_DIR=os.path.join(WORKDIR, ip))
    nodes[ip] = subprocess.Popen([BINARY, ip], stdout=log, stderr=subprocess.STDOUT, env=env)


def stop(ip):
    nodes[ip].kill()
    nodes[ip].wait()


def node_log(ip):
    with open(os.path.join(WORKDIR, f"{ip}.log")) as f:
        return f.read()


def session_on(ip, consistency=ConsistencyLevel.ONE, keyspace=None):
    """A session that only talks to one node, so we know who coordinates."""
    profile = ExecutionProfile(
        load_balancing_policy=WhiteListRoundRobinPolicy([ip]), consistency_level=consistency
    )
    cluster = Cluster([ip], execution_profiles={EXEC_PROFILE_DEFAULT: profile})
    return cluster, cluster.connect(keyspace)


def wait_for(predicate, timeout=20, what="condition"):
    deadline = time.time() + timeout
    while time.time() < deadline:
        if predicate():
            return
        time.sleep(0.5)
    raise AssertionError(f"timed out waiting for {what}")


def expect_error(error_type, fn, contains=""):
    try:
        fn()
    except error_type as e:
        assert contains in str(e), f"expected '{contains}' in '{e}'"
        return
    except NoHostAvailable as e:
        errors = list(e.errors.values())
        assert errors and isinstance(errors[0], error_type), f"unexpected {errors}"
        return
    raise AssertionError(f"expected {error_type.__name__}")


def test_discovery_and_schema(session, cluster):
    hosts = sorted(h.address for h in cluster.metadata.all_hosts())
    assert hosts == IPS, hosts
    assert cluster.protocol_version == 4
    local = session.execute("SELECT cluster_name, release_version FROM system.local").one()
    assert local.cluster_name == "Rustic Cluster"

    session.execute(
        "CREATE KEYSPACE demo WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 3}"
    )
    expect_error(
        Exception,
        lambda: session.execute(
            "CREATE KEYSPACE demo WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 3}"
        ),
        "already exists",
    )
    session.set_keyspace("demo")
    session.execute(
        """CREATE TABLE flights (
               airport text, day date, flight text, status text, altitude int,
               PRIMARY KEY ((airport, day), flight)
           ) WITH CLUSTERING ORDER BY (flight DESC)"""
    )
    table = cluster.metadata.keyspaces["demo"].tables["flights"]
    assert [c.name for c in table.partition_key] == ["airport", "day"]
    assert [c.name for c in table.clustering_key] == ["flight"]
    # Every node agrees on the schema version.
    assert cluster.control_connection.wait_for_schema_agreement()


def test_crud(session):
    insert = session.prepare(
        "INSERT INTO flights (airport, day, flight, status, altitude) VALUES (?, ?, ?, ?, ?)"
    )
    day = datetime.date(2024, 12, 25)
    for i in range(5):
        session.execute(insert, ("AEP", day, f"AR{i}", "scheduled", i * 1000))

    rows = list(session.execute("SELECT flight FROM flights WHERE airport = 'AEP' AND day = '2024-12-25'"))
    assert [r.flight for r in rows] == ["AR4", "AR3", "AR2", "AR1", "AR0"]  # DESC clustering
    rows = list(
        session.execute(
            "SELECT flight FROM flights WHERE airport = 'AEP' AND day = '2024-12-25' ORDER BY flight ASC LIMIT 2"
        )
    )
    assert [r.flight for r in rows] == ["AR0", "AR1"]

    session.execute(
        "UPDATE flights SET status = 'boarding' WHERE airport = 'AEP' AND day = '2024-12-25' AND flight = 'AR1'"
    )
    row = session.execute(
        "SELECT status, altitude FROM flights WHERE airport = 'AEP' AND day = %s AND flight = 'AR1'", (day,)
    ).one()
    assert (row.status, row.altitude) == ("boarding", 1000)

    # INSERT on an existing primary key replaces values (upsert).
    session.execute(insert, ("AEP", day, "AR2", "landed", None))
    row = session.execute("SELECT * FROM flights WHERE airport = 'AEP' AND day = %s AND flight = 'AR2'", (day,)).one()
    assert (row.status, row.altitude) == ("landed", None)

    session.execute("DELETE FROM flights WHERE airport = 'AEP' AND day = %s AND flight = 'AR3'", (day,))
    count = session.execute("SELECT count(*) FROM flights WHERE airport = 'AEP' AND day = %s", (day,)).one()
    assert count.count == 4

    rows = session.execute(
        "SELECT flight FROM flights WHERE airport = 'AEP' AND day = %s AND flight IN ('AR0', 'AR4', 'ZZ')", (day,)
    )
    assert sorted(r.flight for r in rows) == ["AR0", "AR4"]

    expect_error(InvalidRequest, lambda: session.execute("SELECT * FROM flights WHERE status = 'landed'"), "ALLOW FILTERING")
    rows = session.execute("SELECT flight FROM flights WHERE status = 'landed' ALLOW FILTERING")
    assert [r.flight for r in rows] == ["AR2"]

    session.execute("DELETE FROM flights WHERE airport = 'AEP' AND day = %s", (day,))
    assert session.execute("SELECT count(*) FROM flights WHERE airport = 'AEP' AND day = %s", (day,)).one().count == 0


def test_types(session):
    session.execute(
        """CREATE TABLE everything (
               id uuid PRIMARY KEY, t text, i int, b bigint, s smallint, ti tinyint, f float, d double,
               bo boolean, ts timestamp, dt date, tm time, bl blob, ip inet, tu timeuuid,
               l list<int>, st set<text>, m map<text, int>
           )"""
    )
    key = uuid.uuid4()
    when = datetime.datetime(2024, 12, 25, 10, 30, 0, 123000)
    values = (
        key, "hola ñandú", -7, 2**40, 300, -3, 1.5, 2.25, True, when, datetime.date(2025, 1, 2),
        3_600_000_000_000, b"\x00\x01", "10.0.0.2", uuid.uuid1(), [3, 1, 2], {"b", "a"}, {"x": 1},
    )
    session.execute(
        session.prepare(
            "INSERT INTO everything (id, t, i, b, s, ti, f, d, bo, ts, dt, tm, bl, ip, tu, l, st, m) "
            "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
        ),
        values,
    )
    r = session.execute("SELECT * FROM everything WHERE id = %s", (key,)).one()
    assert r.t == "hola ñandú" and r.i == -7 and r.b == 2**40 and r.s == 300 and r.ti == -3
    assert r.f == 1.5 and r.d == 2.25 and r.bo is True and r.ts == when
    assert str(r.dt) == "2025-01-02" and r.tm.nanosecond_time == 3_600_000_000_000
    assert r.bl == b"\x00\x01" and r.ip == "10.0.0.2" and r.tu == values[14]
    assert r.l == [3, 1, 2] and r.st == {"a", "b"} and r.m == {"x": 1}

    # Literals written in CQL text are converted to the same types.
    session.execute(
        "INSERT INTO everything (id, ts, tu, st) VALUES (uuid(), '2024-12-25 10:30:00+0000', now(), {'z'})"
    )
    assert session.execute("SELECT count(*) FROM everything").one().count == 2


def test_batch_ttl_and_lwt(session):
    session.execute("CREATE TABLE kv (k int PRIMARY KEY, v text)")
    batch = BatchStatement()
    insert = session.prepare("INSERT INTO kv (k, v) VALUES (?, ?)")
    for i in range(10):
        batch.add(insert, (i, f"v{i}"))
    session.execute(batch)
    assert session.execute("SELECT count(*) FROM kv").one().count == 10

    session.execute("INSERT INTO kv (k, v) VALUES (100, 'short lived') USING TTL 1")
    time.sleep(1.5)
    assert session.execute("SELECT * FROM kv WHERE k = 100").one() is None

    applied = session.execute("INSERT INTO kv (k, v) VALUES (1, 'other') IF NOT EXISTS").one()
    assert applied[0] is False
    applied = session.execute("INSERT INTO kv (k, v) VALUES (200, 'new') IF NOT EXISTS").one()
    assert applied[0] is True


def test_hinted_handoff_and_read_repair(session):
    """Writes reach a replica that was down, through hints or read repair."""
    # 1. Hinted handoff: write with QUORUM while a node is down.
    stop("127.0.0.4")
    _, s2 = session_on("127.0.0.2", ConsistencyLevel.QUORUM, "demo")
    wait_for(
        lambda: _try(lambda: s2.execute(SimpleStatement("SELECT * FROM kv WHERE k = 1", consistency_level=ConsistencyLevel.ALL))) is Unavailable,
        what="the cluster to notice the node is down",
    )
    for i in range(300, 320):
        s2.execute("INSERT INTO kv (k, v) VALUES (%s, 'hinted')", (i,))
    start("127.0.0.4")
    wait_for(lambda: "delivered" in node_log("127.0.0.2"), what="hints to be delivered")
    _, s4 = session_on("127.0.0.4", ConsistencyLevel.ALL, "demo")
    rows = s4.execute("SELECT v FROM kv WHERE k IN (300, 310, 319)")
    assert [r.v for r in rows] == ["hinted"] * 3

    # 2. Read repair: same thing, but the hints are lost.
    stop("127.0.0.4")
    wait_for(
        lambda: _try(lambda: s2.execute(SimpleStatement("SELECT * FROM kv WHERE k = 1", consistency_level=ConsistencyLevel.ALL))) is Unavailable,
        what="the cluster to notice the node is down",
    )
    s2.execute("INSERT INTO kv (k, v) VALUES (400, 'repaired')")
    for ip in IPS:
        shutil.rmtree(os.path.join(WORKDIR, ip, "hints"), ignore_errors=True)
        os.makedirs(os.path.join(WORKDIR, ip, "hints"), exist_ok=True)
    start("127.0.0.4")
    wait_for(
        lambda: _try(lambda: s2.execute(SimpleStatement("SELECT * FROM kv WHERE k = 1", consistency_level=ConsistencyLevel.ALL))) is None,
        what="the node to be back",
    )
    row = s2.execute(SimpleStatement("SELECT v FROM kv WHERE k = 400", consistency_level=ConsistencyLevel.ALL)).one()
    assert row.v == "repaired"
    assert "read repair" in node_log("127.0.0.2")


def test_cqlsh():
    """The real cqlsh can connect, describe and query. Skipped if not installed."""
    cqlsh = shutil.which("cqlsh")
    if cqlsh is None:
        print("skip test_cqlsh (pip install cqlsh to run it)")
        return
    script = (
        "DESCRIBE KEYSPACES; USE demo; DESCRIBE TABLE kv; "
        "SELECT v FROM kv WHERE k = 400; SELECT count(*) FROM kv WHERE k IN (1, 2);"
    )
    out = subprocess.run(
        [cqlsh, IPS[0], "9042", "-e", script], capture_output=True, text=True, timeout=60
    )
    assert out.returncode == 0, out.stderr
    for expected in ("demo", "CREATE TABLE demo.kv", "repaired", "(1 rows)"):
        assert expected in out.stdout, f"'{expected}' not in cqlsh output:\n{out.stdout}"
    print("ok  test_cqlsh")


def _try(fn):
    try:
        fn()
        return None
    except Unavailable:
        return Unavailable
    except NoHostAvailable as e:
        errors = list(e.errors.values())
        return Unavailable if errors and isinstance(errors[0], Unavailable) else type(e)
    except Exception as e:  # noqa: BLE001
        return type(e)


def main():
    for ip in IPS:
        start(ip)
    time.sleep(3)
    cluster = Cluster([IPS[0]])
    try:
        session = cluster.connect()
        for test in (test_discovery_and_schema, test_crud, test_types, test_batch_ttl_and_lwt):
            test(session) if test is not test_discovery_and_schema else test(session, cluster)
            print(f"ok  {test.__name__}")
        test_hinted_handoff_and_read_repair(session)
        print("ok  test_hinted_handoff_and_read_repair")
        test_cqlsh()
    except Exception:
        for ip in IPS:
            print(f"----- {ip} log (last 40 lines) -----")
            print("\n".join(node_log(ip).splitlines()[-40:]))
        raise
    finally:
        cluster.shutdown()
        for ip in IPS:
            if nodes[ip].poll() is None:
                stop(ip)
        shutil.rmtree(WORKDIR, ignore_errors=True)
    print("all integration tests passed")


if __name__ == "__main__":
    sys.exit(main())
