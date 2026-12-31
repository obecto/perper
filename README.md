# Perper

**Perper is a library for data streams that you describe once and then read in any way you need.** You
write how the records of a source are obtained. Perper computes what is missing, stores it, and gives
the same records to every reader, whether they ask for last month, for the last minute, or for what
arrives next. The core is written in Rust and the interface is Python.

> [!NOTE]
> This is a preliminary version, and the interface may still change. It has no package on PyPI or
> crates.io yet, so you build it from source. The `perper` package currently on PyPI is an earlier
> library with a different design. `pip install perper` does not give you what this page describes.

## What is it for?

Many programs work with records that have an order: sensor readings, log lines, measurements, results
of a long computation. The same questions come back each time. Which part do I already have? Is this
hole a quiet night or a lost connection? Who else is computing the same thing right now? How do I go
from the stored records to the live ones without losing any?

With Perper you answer only one question: how to get the records between two keys, or the new ones as
they arrive. It does the rest:

<p align="center">
  <img src="docs/images/perper-flow.png" width="440" alt="Your source, with history, live records or both, feeds Perper. Perper writes to and reads from Delta Lake tables in a directory or on S3. From Perper you read a period, follow live records or compute another stream.">
</p>

It is useful when

- records are slow or expensive to get, and several programs need them
- you have to know which periods are complete, and not only which rows you have
- the same data is read as history and live
- a result depends on other streams, and you want to know from which version it was computed

It is more than you need for data that fits in one file and is read by one program.

## Install it from source

You need Linux, Python 3.11 or newer, and [Rust](https://rustup.rs) 1.95 or newer. The first build
compiles the storage libraries too and takes a while.

```sh
git clone https://github.com/obecto/perper
cd perper
python3 -m venv .venv
. .venv/bin/activate
pip install .
```

`pip install ".[ray]"` adds what is needed to share the work on a [Ray](https://www.ray.io) cluster.
Use only a cluster in which you trust every participant: errors travel between its processes as pickled
Python objects, and reading such an object can run code.

## A few examples

**Describe a stream.** Each record has a key and a value. The keys give the order. Here the key is the
minute:

```python
import asyncio

from perper import VirtualStream


class Temperature(VirtualStream):
    async def enumerate_range(self, from_key, to_key, cancellation_token=None):
        for minute in range(from_key, to_key + 1):
            yield minute, 20.0 + minute % 5


async def main():
    fahrenheit = Temperature().map(lambda minute, celsius: celsius * 9 / 5 + 32)
    async for minute, value in fahrenheit.enumerate_range(0, 3):
        print(minute, value)


asyncio.run(main())
```

```text
0 68.0
1 69.8
2 71.6
3 73.4
```

**Read a period.** The `VirtualStream` above computes its records again at every read. To store them,
describe the source as a `VirtualDatasetWorker`, where `_retrieve_range` does what `enumerate_range` did,
and make a dataset from it with `VirtualDataset.create`. Save this as `temperature.py`:

```python
# temperature.py
import asyncio
from pathlib import Path

import pyarrow as pa

from perper import StorageConfig, VirtualDataset, VirtualDatasetWorker


class Temperature(VirtualDatasetWorker):
    schema = pa.schema([("celsius", pa.float64())])
    params_schema = {"room": str}

    async def _retrieve_range(self, from_key, to_key):
        print(f"asking the sensor in the {self.params['room']} for {from_key} to {to_key}")
        for minute in range(from_key, to_key + 1):
            yield minute, {"celsius": 20.0 + minute % 5}


def temperature(room):
    Path("data").mkdir(exist_ok=True)
    storage = StorageConfig.local("data", cache_dir="cache")
    return VirtualDataset.create("temperature", Temperature, params={"room": room}, storage=storage)


async def main():
    kitchen = temperature("kitchen")
    for first, last in [(0, 59), (30, 89)]:
        readings = [item async for item in kitchen.to_stream().enumerate_range(first, last)]
        print(len(readings), "readings")
    await kitchen.close()


if __name__ == "__main__":
    asyncio.run(main())
```

The two periods overlap, and the second read asks the sensor only for the new part:

```text
asking the sensor in the kitchen for 0 to 59
60 readings
asking the sensor in the kitchen for 60 to 89
60 readings
```

**See what is missing.** Perper keeps a record of the periods that are covered, so a period that nobody
has computed is never mistaken for silence. A reader can also ask only for what is stored. This example
continues the previous one, so run `python temperature.py` first and then this program in the same folder:

```python
import asyncio

from perper import UncoveredError
from temperature import temperature


async def main():
    kitchen = temperature("kitchen")
    print("missing:", await kitchen.find_gaps(0, 119))

    stored = kitchen.to_stream(pin=False)  # only reads, computes nothing
    last = None
    try:
        async for minute, reading in stored.enumerate_range(80, 119):
            last = minute
    except UncoveredError as error:
        print(f"stopped after {last}: {error}")

    await kitchen.ensure_data(0, 119)
    print("missing:", await kitchen.find_gaps(0, 119))
    await kitchen.close()


asyncio.run(main())
```

```text
missing: [(90, 119)]
stopped after 89: version 3 of the dataset 'temperature' does not cover [90, 119]
asking the sensor in the kitchen for 90 to 119
missing: []
```

By default, reading computes any periods that are not covered and pins the version of the table that it
reads: a note in the storage protects its files from being cleaned up. With `pin=False` a stream only
reads. It writes nothing to the storage, only to the local cache, and stops with an error at the first
period that is not covered. A declared gap, where records of a live source may be lost, counts as covered
and does not stop it. `find_incomplete` shows these gaps too.

**Follow live data.** The source gives records as they arrive. Each one is written to a journal on the
local disk before anybody sees it, and is stored with the rest soon after:

```python
import asyncio
from pathlib import Path

import pyarrow as pa

from perper import LocalBackend, StorageConfig, VirtualDataset, VirtualDatasetWorker
from perper.live import LiveConfig, Rows


class Doorbell(VirtualDatasetWorker):
    schema = pa.schema([("visitor", pa.string())])

    async def _retrieve_live(self, cancellation_event):
        for visitor in ("Ada", "Grace", "Alan"):
            await asyncio.sleep(0.1)
            yield self.context.receive_key(), {"visitor": visitor}  # the key is the time of arrival
        await cancellation_event.wait()


async def main():
    Path("data").mkdir(exist_ok=True)
    doorbell = VirtualDataset.create(
        "doorbell",
        Doorbell,
        storage=StorageConfig.local("data", cache_dir="cache"),
        backend=LocalBackend(live=LiveConfig(journal_dir="journal")),
    )
    visitors = []
    subscription = await doorbell.subscribe()
    async for event in subscription:  # records, and also watermarks, losses and late changes
        if isinstance(event, Rows):
            visitors += [item["visitor"] for _, item in event.rows]
        if len(visitors) == 3:
            break
    print(visitors)
    await subscription.close()
    await doorbell.close()


asyncio.run(main())
```

```text
['Ada', 'Grace', 'Alan']
```

## How it works

**A dataset is known by its definition.** Its name, the version of its code, its parameters and its
inputs make its identity. Whoever uses the same definition finds the same stored records.

**Each key is computed once.** Readers that need the same missing period share one computation. Without
Ray they share it inside one process, if they use the same local backend. With Ray all processes of a
cluster share it, if they use the same Ray namespace and compatible settings.

**Records and proof belong together.** Rows and the statement that their period is covered are stored in
one transaction. After a crash a period is either covered, with all rows that were published for it, or
still open.

**Versions stay readable.** Each change makes a new version of the table. A read of a fixed version,
`to_stream(version=...)`, stays the same when late records arrive or an interval is corrected. A read
that also fills gaps can go on with newer versions, and it does not check again what it has already
given. Results that depend on a corrected interval are computed again by the application, not by Perper.

**The core stands alone.** The Rust crate `perper-core` needs neither Python nor Ray nor storage, so a Rust
program can embed it. See the
[example](crates/perper-core/examples/rolling_sum_embedded.rs).

## Limitations

- The interface and the format of the stored tables may change between versions.
- Keys of stored datasets are 64-bit integers, for example a time in nanoseconds.
- It is developed and tested on Linux only.
- Only one process can write to a table at a time. If another takes over, further writes from the first
  are rejected.
- An S3-compatible service must be able to create an object only if it does not exist. Without that
  Perper only reads from it.
- An operator written in Rust cannot be used from Python yet, except for the rolling sum that serves as
  an example.
- On Ray it is tested with two nodes on one machine, and not yet on separate machines.

## State of the project

Streams, stored datasets, the catalog, live capture, maintenance of the tables and the Ray backend work
and have tests. Storage is tested on local directories and against a small S3 server inside the tests.
Optionally, the tests also run against a real service (see [CONTRIBUTING.md](CONTRIBUTING.md#run-the-tests)).
They have passed on one that is compatible with S3 and supports conditional writes.

Next come a stable interface and the first packages. There is no date for them.

## Learn more and take part

- [docs/architecture.md](docs/architecture.md) is the specification. The numbers such as §5.2 in the
  comments of the code refer to it.
- [CONTRIBUTING.md](CONTRIBUTING.md) describes how to run the tests and suggest a change.
- Questions and problems are welcome in the [issues](https://github.com/obecto/perper/issues).

## License

[MIT](LICENSE)
