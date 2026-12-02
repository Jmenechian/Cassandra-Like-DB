# Cassandra-Like DB

[![CI](https://github.com/Jmenechian/Cassandra-Like-DB/actions/workflows/ci.yml/badge.svg)](https://github.com/Jmenechian/Cassandra-Like-DB/actions/workflows/ci.yml)

A distributed database inspired by Cassandra, written from scratch in Rust. We built it as a team of four for Taller de Programación at FIUBA. To show it working, we also built a flight-tracking app on top of it: a simulator writes flight positions to the cluster and a GUI shows them on a map.

How it works:

- There is no master. Data is split across nodes with consistent hashing, so any node can take a query and forward it to the right ones.
- Nodes find each other and detect failures through a gossip protocol.
- Each row is stored on three nodes. The client can ask for consistency ONE or QUORUM. Replicas that fall behind get fixed with read repair, and writes meant for a node that's down are kept (hinted handoff) and sent to it when it comes back.
- Queries use a subset of CQL with our own lexer and parser. Client and server talk through a binary protocol based on Cassandra's.
- Each node runs in Docker. `start.sh n` generates a compose file for n nodes, and you can kill or add nodes while it's running.

What I worked on: together with the team I worked on the core of the database: consistent hashing, replication, read repair, hinted handoff, the CQL parser and the binary protocol. On my own I built the client/server communication, query processing, consistency levels (ONE/QUORUM), most of the GUI and the flight simulator that feeds it.


## Use it with real Cassandra tools

Every node also speaks the **CQL native protocol v4** on port 9042, the same protocol Apache Cassandra uses. That means the official Cassandra drivers and `cqlsh` work with it unchanged: they connect, find the other nodes, read the schema, and run queries.

```text
$ cqlsh 127.0.0.2
Connected to Rustic Cluster at 127.0.0.2:9042
[cqlsh 6.2.2 | Cassandra 4.0.11 | CQL spec 3.4.5 | Native protocol v4]
cqlsh> CREATE KEYSPACE demo WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 3};
cqlsh> USE demo;
cqlsh:demo> CREATE TABLE flights (airport text, day date, flight text, status text,
        ...   PRIMARY KEY ((airport, day), flight)) WITH CLUSTERING ORDER BY (flight DESC);
cqlsh:demo> INSERT INTO flights (airport, day, flight, status) VALUES ('AEP', '2024-12-25', 'AR1', 'boarding');
cqlsh:demo> SELECT * FROM flights WHERE airport = 'AEP' AND day = '2024-12-25';

 airport | day        | flight | status
---------+------------+--------+----------
     AEP | 2024-12-25 |    AR1 | boarding

(1 rows)
```

```python
import datetime
from cassandra.cluster import Cluster  # pip install cassandra-driver

session = Cluster(["127.0.0.2"]).connect("demo")
insert = session.prepare("INSERT INTO flights (airport, day, flight, status) VALUES (?, ?, ?, ?)")
session.execute(insert, ("EZE", datetime.date(2024, 12, 25), "AR2", "landed"))
```

### Run a local cluster

On Linux every `127.x.x.x` address is loopback, so three nodes can run on one machine:

```bash
cargo build --bin server
for ip in 127.0.0.2 127.0.0.3 127.0.0.4; do
  NODE_SEEDS=127.0.0.2,127.0.0.3,127.0.0.4 ./target/debug/server $ip &
done
pip install cqlsh
cqlsh 127.0.0.2
```

On macOS, add the addresses first with `sudo ifconfig lo0 alias 127.0.0.2 up` (and `.3`, `.4`). With Docker, `./start.sh 3 && docker compose up` publishes node 2 on `localhost:9042`, node 3 on `localhost:9043`, and so on.

### How it works

```mermaid
flowchart LR
    D[Driver or cqlsh] -->|CQL native protocol v4| S[server.rs<br/>frames, prepared statements]
    S --> P[cql.rs<br/>tokenizer and parser]
    P --> E[executor.rs<br/>INSERT / UPDATE / DELETE / SELECT / DDL]
    E --> C[cluster.rs<br/>consistency, hints, read repair]
    C -->|ring from gossip +<br/>consistent hashing| R1[(replica)]
    C --> R2[(replica)]
    C --> R3[(replica)]
```

The code lives in [`src/native`](src/native). Membership comes from the existing gossip protocol and replicas are chosen with the existing consistent hashing ring, so the new tables are spread over the same nodes as the flight tables. What the new layer adds:

- **Typed storage.** Each cell keeps its value and the timestamp of the write that produced it. Writes, deletes (tombstones), hints and repairs are all "merge this partition", and merging keeps the newest cell (last write wins). Applying a write twice or in another order gives the same result, which is what makes retries and repairs safe. Every change goes to a commit log first and is replayed on restart.
- **Tunable consistency.** The coordinator sends each write to every replica and answers when enough of them acknowledged (`ONE`, `TWO`, `THREE`, `QUORUM`, `ALL`, `LOCAL_*`, `ANY`). If too few replicas are up it returns a real `Unavailable` error, which drivers understand. The keyspace's `replication_factor` is respected.
- **Hinted handoff.** Writes for a replica that is down are saved as hints and delivered when gossip says it is back.
- **Read repair.** Reads ask every live replica, merge the answers, and send the merged partition to any replica that was behind.
- **Schema propagation.** Every node has the full catalog. DDL is pushed to all live nodes before the client gets an answer, and nodes compare catalogs in the background so a node that was down catches up. `schema_version` is a hash of the catalog, so drivers can check schema agreement.
- **The tables drivers expect.** `system.local`, `system.peers` and `system_schema.*` are generated from the gossip state and the catalog, which is how drivers discover the other nodes and build their schema metadata. `DESCRIBE` runs on the server, like Cassandra 4.0.

### What is supported

| Area | Supported |
| :--- | :--- |
| Protocol | v3 and v4: `OPTIONS`, `STARTUP`, `REGISTER`, `QUERY`, `PREPARE`, `EXECUTE`, `BATCH` |
| DDL | `CREATE`/`DROP KEYSPACE` (SimpleStrategy, NetworkTopologyStrategy), `CREATE`/`DROP`/`TRUNCATE TABLE`, `USE`, `DESCRIBE` |
| Keys | Composite partition keys, clustering columns with `ASC`/`DESC` order |
| Writes | `INSERT`, `UPDATE`, `DELETE` (rows, columns, partitions), `USING TTL`, `USING TIMESTAMP`, `BEGIN BATCH`, `IF [NOT] EXISTS` |
| Reads | `=`, `IN`, ranges on clustering columns, `ALLOW FILTERING`, `ORDER BY`, `LIMIT`, `DISTINCT`, `count(*)`, `writetime()` |
| Types | `text`, `ascii`, `int`, `bigint`, `smallint`, `tinyint`, `float`, `double`, `boolean`, `timestamp`, `date`, `time`, `uuid`, `timeuuid`, `inet`, `blob`, `list`, `set`, `map` |
| Functions | `now()`, `uuid()`, `toTimestamp(now())`, `currentTimestamp()` |

Not supported yet: authentication, compression, paging (results come in one page), secondary indexes, materialized views, user defined types, counters, static columns, updating single collection elements, and range deletes. `IF` conditions are checked with a read before the write, not with Paxos, so they are not safe under concurrent writers. Server pushed events are not sent. The tokens in `system.local` are this project's ring positions, not Murmur3 tokens, so token-aware routing in drivers only picks a coordinator; any node can coordinate any query.

### Ports

| Port | Used for |
| :--- | :--- |
| 9042 | CQL native protocol (drivers, cqlsh) |
| 7001 | Node to node traffic for native protocol tables |
| 8000 | The original client protocol (GUI, simulator, `client` binary) |
| 7000 | Node to node traffic for the flight tables |
| 9000 | Gossip |

### Tests

```bash
cargo test                                         # unit tests
pip install cassandra-driver cqlsh
cargo build --bin server
python tests/integration/test_cassandra_driver.py  # 3 node cluster + real driver and cqlsh
```

The integration test starts three nodes and uses the official DataStax Python driver to create a schema, write and read every supported type, run batches, TTLs and `IF NOT EXISTS`, and then kills a node to check that hinted handoff and read repair bring it back up to date. CI runs it on every push.

---

# Taller de Programacion {Grupo: Ferris}

## Integrantes
- Benito, Agustin
- Menechian, Javier
- La Rosa, Martina
- Levi, Dolores

## Como usar 

A continuacion se detallan los pasos para compilar y ejecutar el programa.

### Compilacion
```cargo build```

### Como correr

- Para orrer el Servidor -> `cargo run --bin server <n>`
- Para correr el Cliente -> `cargo run --bin client <n>`
- Para correr la UI -> `cargo run --bin gui <n>`
- Para correr el Simulador de vuelos -> `cargo run --bin simulator`

_Siento el `<n>` el numero de nodo._

### Como testear
```cargo test```

##

### Como cliente por terminal, se puede: 

-  Crear tablas de "Estado de los vuelos"
``` sql
CREATE TABLE origin  (airport STR, destination STR, date DATETIME, flight STR, status STR, timestamp TIMESTAMP, PRIMARY KEY (airport, date, flight)) WITH CLUSTERING ORDER BY (timestamp ASC)
CREATE TABLE destination (airport STR, origin STR, date DATETIME, flight STR, status STR, timestamp TIMESTAMP, PRIMARY KEY (airport, date, flight)) WITH CLUSTERING ORDER BY (timestamp ASC)
```

- Intertar nuevos vuelos:
``` sql
INSERT INTO origin (airport, destination, date, flight, status) VALUES (AEP, MEX, 25-12-24, 123, scheduled)
INSERT INTO destination (airport, origin, date, flight, status) VALUES (AEP, MEX, 25-12-24, 123, scheduled)
``` 

- Ver valores de vuelos:
``` sql
SELECT * FROM origin WHERE date = 25-12-24 AND airport = AEP
``` 

- Actualizar vuelos:
``` sql
UPDATE origin SET status = boarding WHERE flight = 101 AND airport = MEX AND date = 24-12-24
```

- Borrar vuelos:
``` sql
DELETE FROM origin WHERE flight = 101 AND airport = MEX AND date = 24-12-24
```

### Docker
(Se usa sólo para server).

#### Crear el Docker Compose
``` bash
./start.sh n
```
Siendo n la cantidad de nodos que se desean levantar.

#### Iniciar nodos
```bash
docker compose up
```

#### Cliente:
``` bash
cargo run --bin client 127.0.0.1 800n
```

#### GUI:
``` bash
cargo run --bin gui 127.0.0.1 800n
```

#### Simulador:
``` bash
cargo run --bin simulator 127.0.0.1 800n
```

#### Agregar un nuevo servidor:
```bash
docker run -d \
  --name node7 \
  --network network_net \
  --ip 10.0.0.7\
  -p 8007:8000 \
  -v $(pwd):/app \
  -v $(pwd)/data_8007/tables:/app/src/tables \
  -v $(pwd)/data_8007/logger:/app/src/loggerstuff/logs \
  -v $(pwd)/data_8007/hinted_handoff:/app/src/tables/logs \
  -v $(pwd)/target:/app/target \
  -w /app \
  rust:1.81 \
  bash -c 'apt-get update && apt-get install -y iputils-ping && cargo run --bin server 10.0.0.7'
```

##### Otro servidor de ejemplo
```bash
docker run -d \
  --name node8 \
  --network network_net \
  --ip 10.0.0.8\
  -p 8008:8000 \
  -v $(pwd):/app \
  -v $(pwd)/data_8008/tables:/app/src/tables \
  -v $(pwd)/data_8008/logger:/app/src/loggerstuff/logs \
  -v $(pwd)/data_8008/hinted_handoff:/app/src/tables/logs \
  -v $(pwd)/target:/app/target \
  -w /app \
  rust:1.81 \
  bash -c 'apt-get update && apt-get install -y iputils-ping && cargo run --bin server 10.0.0.8'
```


#### Para matar un nodo:
```bash
docker kill --signal=SIGINT container_name
```

