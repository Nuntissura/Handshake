# Checks

Checks live here, outside the product code. There is one folder for each crate:

```
tests/<crate_name>/Cargo.toml
tests/<crate_name>/tests/<topic>.rs
```

Each folder is a small cargo package of its own. It names the product crate as a path dependency and uses only
its public functions. Test data and helpers stay in that folder. Product folders hold no test code.

Start all checks, or those of the crates you name, from any folder:

```
node tests/run.mjs
node tests/run.mjs <crate_name>
```

The command ends with an error when a check fails, and says so when there are no checks.
