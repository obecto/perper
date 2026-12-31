# Contributing to Perper

Thank you for taking a look. Perper is a preliminary version, so questions and reports of what was
unclear are as useful as code.

## Share an idea or a problem

Open an [issue](https://github.com/obecto/perper/issues) if something does not work, is hard to
understand, or is missing for your case. A short program that shows the problem helps more than a long
description. Please leave out passwords, keys and private data.

## Change something

- For a typo or a clearer sentence, open a pull request directly.
- For a change in behavior, open an issue first, so we can agree on it before you spend time.
- Keep each pull request to one change, with a test that fails without it.
- If behavior changes, update the [specification](docs/architecture.md) in the same pull request.

## Where things are

| Path | What it holds |
|---|---|
| `crates/perper-core` | Identity, ranges, coordination and operators. No Python, Ray, storage or network. |
| `crates/perper-delta` | Parquet files, Delta Lake tables, the local cache and maintenance. |
| `crates/perper-pyo3` | The Python extension module `perper._core`. |
| `python/perper` | The Python interface. Only `perper.ray` imports Ray. |
| `tests` | The tests of the Python interface. |

Importing the package starts nothing, and the library must not depend on any particular application.

## Run the tests

You need Rust 1.95 or newer and Python 3.11 or newer. In a virtual environment:

```sh
cargo test --locked --all-targets
pip install ".[ray]" pytest
python -m pytest
```

Without Ray (`pip install . pytest`) the tests that need a cluster are skipped.

The tests against a real S3 service are off unless you turn them on with the settings below. Each test
writes only to a new folder of its own under `PERPER_TEST_S3_PREFIX`, and at the end it removes only that
folder. A test that is killed can leave its folder behind.

```sh
export PERPER_TEST_S3_ENDPOINT=https://... PERPER_TEST_S3_REGION=...
export PERPER_TEST_S3_BUCKET=... PERPER_TEST_S3_PREFIX=perper-tests
export AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=...
python -m pytest tests/test_s3_service.py
cargo test -p perper-delta --test delta real_service -- --ignored --nocapture
```

By contributing, you agree that your work is available under the [MIT license](LICENSE).
