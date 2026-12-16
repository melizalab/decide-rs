# decide

`decide` is an event-driven framework for running behavioral experiments on low-cost, single-board computers like the Beaglebone Black. These computers can directly interface with hardware components using digital input/output lines, I2C and SPI buses, USB, etc. This repository is a Rust workspace with crates that implement the `controller`, which acts as a broker for clients to interact with the hardware components. Clients can send requests to change the state of components (e.g., to turn on a light, play an acoustic stimulus, or activate a feeder) and can subscribe to be notified of changes in component state, which can include the results of requests as well as events produced by the subject (e.g., by pecking a key).

## contents

The source for the controller is organized into several modular crates so that it can be extended to work with different kinds of components and configurations.

- `decide-core`: the main logic for initializing components and routing messages between clients and components
- `decide-protocol`: defines how clients communicate with the controller using zeromq sockets. Contains protobuf definitions, error types, the `Component` trait, and trait implementations for transforming between `tmq::Multipart` messages and the types used internally
- `components/*`: crates with a type that implements `decide_protocol::Component`

## building and running

Since this workspace only contains a single binary crate, `decide-core`, you can use `cargo build` and `cargo run` as normal. If you want to set feature flags (e.g. `dummy-mode`, see [decide-core/src/lib.rs] for details), you can pass them from the command line, like
`cargo run --features dummy-mode`.

The controller reads its components from `~/.config/decide/components.yml` and refuses to start if any component's configuration is invalid or its hardware can't be set up. To check a components file without starting the controller or touching any hardware, run `decide-core --check-config <file>`. It reports each component with an unknown driver or an invalid configuration, and exits with status 0 if the file is valid and 1 if not. It also warns about likely mistakes the controller ignores: a component name used twice, of which only the last is used, and keys a driver doesn't have.

`decide-core/presets/` (`presets/` in a release) has starting configurations: `base.yml` for the components every box has (house light, stepper motor and sound), and one file per board (`finchboard.yml`, `peckboard.yml`, and a bare `vl53l4cd.yml` or `vcnl4040.yml`). Combine the base with the box's board, then adjust the wiring, in particular the peck keys' `interrupt_offset`, which depends on the cape connector (line 22 to 25 on `gpiochip2`):

```
cat presets/base.yml presets/finchboard.yml > ~/.config/decide/components.yml
decide-core --check-config ~/.config/decide/components.yml
```

The component names are the ones py_crust uses. A test checks that each combination is valid, so the presets can't fall behind the components.

`decide-config` does this for you and keeps an existing file's settings. Stop `decide-core` first, then run it on the box. It finds the hardware: the board's PCF8575 expander and its gpiochip, which board it is (a revised finchboard by its JP3/JP4 straps, a peckboard by its IR emitters, otherwise it asks), which cape connector it's on (a peckboard's is found by itself; for a finchboard it asks you to break a beam), a bare VL53L4CD or VCNL4040, and the sound card. It then proposes the base plus the box's board with that wiring, shows how that differs from the current `components.yml`, and asks before writing it; the old file is kept as `components.yml.bak-<time>`. Components the presets don't name, such as a lever, are kept, and so are settings like the house light's `fake_dawn`; only the wiring changes. Options override what it finds, and what neither finds comes from the current file:

```
decide-config                # detect, show the changes, ask, write
decide-config --check        # show the changes only; exit 1 if there are any
decide-config --board finchboard --interrupt 23    # skip detecting these
decide-config --no-detect --device-chip /dev/gpiochip4
```

If the expander isn't registered with the kernel, `decide-config` prints the command to register it, and offers to run it when run as root.

`decide-core --config-schema` prints a JSON Schema for components files, generated from each component's configuration type and its doc comments. Editors with a YAML language server (VS Code, Neovim, Helix) use it for completion, help on hover and live errors: save it, e.g. as `components.schema.json`, and put `# yaml-language-server: $schema=components.schema.json` at the top of `components.yml`.

Stop the controller with Ctrl-C or SIGTERM (e.g., `systemctl stop`). It stops accepting requests, shuts down each component, and exits. A second signal exits immediately without waiting for components.

To advertise the controller on the local network, start it with `--ssdp`. It then announces itself with SSDP every 30 seconds and answers discovery requests, so monitors such as `birbsitter` can track it. It uses the first non-loopback interface; choose another with `--ssdp-interface <name>`. When the controller stops cleanly, it sends `ssdp:byebye`. When it fails, it sends nothing, so its advertisement expires and monitors can report the failure.

To compile for a specific architecture (Beaglebone Black, in our case), use `cross` (requires `docker` or `podman`):
```bash
cargo install cross
cross build --target armv7-unknown-linux-gnueabihf --release
```

CI also cross-builds `decide-core` for every push and pull request, and keeps the binary for 30 days as an artifact named after the commit. To download it, find the run and use the GitHub CLI:

```bash
gh run list -R melizalab/decide-rs --branch <branch>
gh run download <run-id> -R melizalab/decide-rs --pattern 'decide-core-*'
```

The artifact contains a tarball with the binary. `decide-core -v` prints the commit it was built from as `git_sha`.

## logging
Logging level defaults to INFO, but can be overwritten with `export DECIDE_LOG="value"`

## adding components

1. Design component as a separate crate ("package") under `./components/` according to the [protocol](PROTOCOL.md). Follow `./components/lights` as an example.
2. Include component crate in `decide-core` dependencies (`./decide-core/Cargo.toml`).
3. Import `Component`-implemented struct and add to list of components in `impl_components!` macro in `./decide-core/src/components.rs`
4. Include component crate in the main cargo manifest  (`./Cargo.toml`)

## running tests

The lights integration tests start their own controller. Enable `dummy-mode` to
run the workspace tests without apparatus hardware:

```bash
cargo test --workspace --features decide-core/dummy-mode
```

The integration tests use the controller's localhost ports (7897 and 7898).
Stop any other controller using those ports before running the tests.

## formatting

Format code with `cargo fmt --all` before committing. CI fails if
`cargo fmt --all --check` finds changes. Commits that only reformat code are
listed in `.git-blame-ignore-revs`; to have `git blame` skip them locally, run

```bash
git config blame.ignoreRevsFile .git-blame-ignore-revs
```
