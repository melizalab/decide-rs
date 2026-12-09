# Field checks

Scripts for checking a `decide-core` build on a box with real hardware, such as a CI artifact (`decide-core-<short sha>-armv7-unknown-linux-gnueabihf`). They talk to the controller over its REQ and PUB sockets, using py_crust's generated protobuf modules, and need `pyzmq` and `protobuf`.

| Script | Checks |
| --- | --- |
| `stepper_shutdown_check.py` | The stepper motor goes idle and its PWM is disabled when the controller stops on SIGINT, whether the motor is running or idle (#31). |
