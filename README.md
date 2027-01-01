<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/logo-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="docs/images/logo-light.png">
    <img src="docs/images/logo-light.png" width="220" alt="Perper">
  </picture>
</h1>

<p align="center"><strong>Describe a data stream once, then read it from history or live. Perper computes only what is missing.</strong></p>

<p align="center"><sub>Rust core · Python 3.11+ · Delta Lake · Apache Arrow · Parquet · Ray (optional)</sub></p>

<p align="center"><a href="#quickstart"><strong>Quickstart</strong></a> &nbsp;·&nbsp; <a href="#more-examples">Examples</a> &nbsp;·&nbsp; <a href="#how-it-works">How it works</a> &nbsp;·&nbsp; <a href="#limitations">Limitations</a> &nbsp;·&nbsp; <a href="docs/architecture.md">Specification</a></p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/overview-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="docs/images/overview-light.png">
    <img src="docs/images/overview-light.png" width="600" alt="Your source gives history, live records, or both. Perper asks it only for what is missing. It keeps the records in the order of their keys: some are stored, missing ones are computed once, and live ones follow. They are kept in Delta Lake tables in a directory or on S3. From Perper you read a period, follow live records, or derive a new stream.">
  </picture>
</p>

<div align="center">

| Rust core | Delta Lake | One commit | No server |
| :---: | :---: | :---: | :---: |
| used from Python | on disk or S3 | for rows and proof | runs in your app |

</div>

> [!NOTE]
> **This is a preliminary version.** The interface may still change, and there is no package on PyPI or
> crates.io yet, so you build it from source. The `perper` package that is on PyPI today is an earlier
> library with a different design. `pip install perper` does not give you what this page describes.

## What is it for?

Many programs work with records that have an order: sensor readings, log lines, measurements, results of
a long computation. The same questions come back each time. Which part do I already have? Is this hole a
quiet night or a lost connection? How do I go from the stored records to the live ones?

With Perper you write one thing: how to get the records between two keys, or the new ones as they
arrive. It does the rest. It helps when

- **records are slow or expensive to get**, and several programs need them, such as a weather archive
  behind a slow service
- **you must know which periods are covered**, and not only which rows you have
- **the same data is read as history and live**, for example in a report and on a dashboard
- **a result depends on other streams**, and you want to know from which version it was computed

It is more than you need for data that fits in one file and is read by one program.

## Quickstart

You need Linux, Python 3.11 or newer, and [Rust](https://rustup.rs) 1.95 or newer. The first build also
compiles the storage libraries and takes a while.

```sh
git clone https://github.com/obecto/perper
cd perper
python3 -m venv .venv
. .venv/bin/activate
pip install .
```

Describe a source and read two periods that overlap. Save this as `temperature.py`:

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
        print(f"asking the {self.params['room']} sensor for {from_key} to {to_key}")
        for minute in range(from_key, to_key + 1):
            yield minute, {"celsius": 20.0 + minute % 5}


def storage():
    Path("data").mkdir(exist_ok=True)
    return StorageConfig.local("data", cache_dir="cache")


def temperature(room):
    return VirtualDataset.create(
        "temperature", Temperature, params={"room": room}, storage=storage()
    )


async def main():
    kitchen = temperature("kitchen")
    for first, last in [(0, 59), (30, 89)]:
        stream = kitchen.to_stream()
        readings = [item async for item in stream.enumerate_range(first, last)]
        print(len(readings), "readings")
    await kitchen.close()


if __name__ == "__main__":
    asyncio.run(main())
```

Run `python temperature.py`. The second read asks the sensor only for the new part:

```text
asking the kitchen sensor for 0 to 59
60 readings
asking the kitchen sensor for 60 to 89
60 readings
```

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/reads-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="docs/images/reads-light.png">
    <img src="docs/images/reads-light.png" width="600" alt="Every minute is computed once. The first read, minutes 0 to 59, asks the source. The second read, 30 to 89, takes 30 to 59 from storage and asks the source only for 60 to 89. After both, minutes 0 to 89 are stored and ready for the next reader.">
  </picture>
</p>

Run it again, and it does not ask the sensor at all.

## More examples

The first two continue the quickstart, so run them in the same folder and in this order.

### See what is missing

Perper records which periods are covered, so a period that nobody has computed is never mistaken for
silence. A reader can also ask only for what is stored:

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
    except UncoveredError:
        print("nothing is stored after", last)

    await kitchen.ensure_data(0, 119)
    print("missing:", await kitchen.find_gaps(0, 119))
    await kitchen.close()


asyncio.run(main())
```

```text
missing: [(90, 119)]
nothing is stored after 89
asking the kitchen sensor for 90 to 119
missing: []
```

<details>
<summary>What does <code>pin=False</code> change?</summary>
<br>

By default, reading computes any periods that are not covered and pins the version of the table that it
reads: a note in the storage protects its files from being cleaned up. With `pin=False` a stream only
reads. It writes nothing to the storage, only to the local cache, and stops with an error at the first
period that is not covered.

A declared gap, where records of a live source may be lost, counts as covered and does not stop it.
`find_incomplete` shows these gaps too.

</details>

### Derive a new stream

`map` makes a new stream from an existing one, and `to_dataset` stores its results as well. (For records
that need no storage at all, write a `VirtualStream` instead of a dataset. It computes them at every read.)

```python
import asyncio

from temperature import storage, temperature


def to_fahrenheit(minute, reading):
    return {"fahrenheit": reading["celsius"] * 9 / 5 + 32}


async def main():
    kitchen = temperature("kitchen")
    fahrenheit = kitchen.to_stream().map(to_fahrenheit)
    stored = fahrenheit.to_dataset("fahrenheit", storage=storage())
    async for minute, reading in stored.to_stream().enumerate_range(118, 121):
        print(minute, reading)
    await stored.close()
    await kitchen.close()


asyncio.run(main())
```

Minutes 120 and 121 are new, so the request goes all the way back to the sensor:

```text
asking the kitchen sensor for 120 to 121
118 {'fahrenheit': 73.4}
119 {'fahrenheit': 75.2}
120 {'fahrenheit': 68.0}
121 {'fahrenheit': 69.8}
```

### Follow live records

The source gives records as they arrive. This example stands on its own:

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
            # The key is the time of arrival.
            yield self.context.receive_key(), {"visitor": visitor}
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
    # Events are records, and also watermarks, losses and late changes.
    async for event in subscription:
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

With a journal, each record is on the local disk before anybody sees it. It reaches the table soon after:

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/live-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="docs/images/live-light.png">
    <img src="docs/images/live-light.png" width="600" alt="From arrival to history. A live record arrives and is written to a journal on the local disk before anybody sees it. From there, subscribers get it at once, and the Delta Lake table gets it soon after.">
  </picture>
</p>

## How it works

**A dataset is known by its definition.** Its name, the version of its code, its parameters and its
inputs make its identity. Whoever uses the same definition finds the same stored records.

**Each key is computed once.** Readers that need the same missing period share one computation. Without
Ray they share it inside one process, if they use the same local backend. With Ray all processes of a
cluster share it, if they use the same Ray namespace and compatible settings.

**Rows and proof belong together.** Rows and the statement that their period is covered are stored in
one transaction. After a crash a period is either covered, with all rows that were published for it, or
still open.

**Versions stay readable.** Each change makes a new version of the table. A read of a fixed version,
`to_stream(version=...)`, stays the same when late records arrive or an interval is corrected, for as
long as its files are kept.

<details>
<summary>What if the data changes while I read?</summary>
<br>

A read that also fills gaps can go on with newer versions, and it does not check again what it has
already given. Results that depend on a corrected interval are computed again by the application, not by
Perper.

</details>

### Architecture

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/architecture-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="docs/images/architecture-light.png">
    <img src="docs/images/architecture-light.png" width="600" alt="A Python program uses the Python interface: streams, datasets, live and catalog. The work runs in its process, or on a Ray cluster if you choose. Below it are the Rust crates: perper-delta for tables, files and the local cache, and perper-core for identity, ranges and coordination. A Rust program can use perper-core directly. The Delta Lake tables are in a directory or on S3.">
  </picture>
</p>

The crate `perper-core` needs neither Python nor Ray nor storage, so a Rust program can embed it. See the
[example](crates/perper-core/examples/rolling_sum_embedded.rs).

To share the work on a [Ray](https://www.ray.io) cluster, install with `pip install ".[ray]"`.

> [!WARNING]
> Use only a Ray cluster in which you trust every participant. Errors travel between its processes as
> pickled Python objects, and reading such an object can run code.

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

- The [specification](docs/architecture.md) says what the library promises and how its parts work
  together. It also describes things that do not work yet. The numbers such as §5.2 in the comments of
  the code refer to it.
- [CONTRIBUTING.md](CONTRIBUTING.md) shows where things are, how to run the tests and how to suggest a
  change.
- Questions and problems are welcome in the [issues](https://github.com/obecto/perper/issues).

## License

[MIT](LICENSE)
