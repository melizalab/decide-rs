#!/usr/bin/env python3
"""Field check: decide-core leaves the stepper motor idle after SIGINT (#31).

Starts decide-core, starts the motor through the REQ socket (unless --idle),
sends SIGINT after --delay seconds, and logs each stepper state update and
how long shutdown took. After exit it prints the PWM enable files and a
command for reading the motor lines.

Expected with the fix: running=False is published after SIGINT, decide-core
exits 0 within a second, both PWM enable files read 0, and the motor does
not hold.

Run on the box with the binary under test:

    python3 stepper_shutdown_check.py --decide-core ./decide-core --py-crust ~/py_crust
    python3 stepper_shutdown_check.py --decide-core ./decide-core --py-crust ~/py_crust --idle

Needs pyzmq and protobuf, as py_crust does, and py_crust's generated protobuf
modules. Arguments after `--` are passed to decide-core.
"""
import argparse
import signal
import subprocess
import sys
import time
from pathlib import Path

import zmq

p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
p.add_argument("--decide-core", default="decide-core", help="decide-core binary to run")
p.add_argument("--py-crust", default=str(Path.home() / "py_crust"), help="py_crust checkout")
p.add_argument("--component", default="stepper-motor", help="stepper motor's name in components.yml")
p.add_argument("--idle", action="store_true", help="do not start the motor")
p.add_argument("--run-ms", type=int, default=10000, help="motor timeout_ms to set (default 10000)")
p.add_argument("--delay", type=float, default=1.0, help="seconds between motor start and SIGINT")
p.add_argument("decide_args", nargs="*", help="extra decide-core arguments (after --)")
args = p.parse_args()

sys.path.insert(0, str(Path(args.py_crust) / "scripts" / "lib" / "generator_hex"))
import decide_pb2  # noqa: E402
import stepper_motor_pb2  # noqa: E402

VERSION = b"DCDC01"
REQ_ENDPOINT = "tcp://127.0.0.1:7897"
PUB_ENDPOINT = "tcp://127.0.0.1:7898"
CHANGE_STATE, SET_PARAMETERS = 0x00, 0x10


def log(msg):
    print(f"[{time.monotonic() - T0:7.3f}] {msg}", flush=True)


def request(sock, rtype, wrapper, field, msg):
    body = wrapper()
    getattr(body, field).Pack(msg)  # type URL type.googleapis.com/SmState etc.
    sock.send_multipart([VERSION, rtype.to_bytes(2, "little"), body.SerializeToString(),
                         args.component.encode()])
    if not sock.poll(2000):
        raise SystemExit("no reply from decide-core")
    *_, raw = sock.recv_multipart()
    reply = decide_pb2.Reply()
    reply.ParseFromString(raw)
    result = reply.WhichOneof("result")
    if result == "error":
        raise SystemExit(f"decide-core refused the request: {reply.error}")
    return result


def watch_pubs(sub, seconds):
    deadline = time.monotonic() + seconds
    while sub.poll(max(0, int((deadline - time.monotonic()) * 1000))):
        topic, raw = sub.recv_multipart()
        if topic.decode() != f"state/{args.component}":
            continue
        pub = decide_pb2.Pub()
        pub.ParseFromString(raw)
        state = stepper_motor_pb2.SmState()
        pub.state.Unpack(state)
        log(f"published: running={state.running} direction={state.direction}")


T0 = time.monotonic()
ctx = zmq.Context()
proc = subprocess.Popen([args.decide_core, *args.decide_args])
log(f"started decide-core, pid {proc.pid}")

sub = ctx.socket(zmq.SUB)
sub.connect(PUB_ENDPOINT)
sub.subscribe(b"")
req = ctx.socket(zmq.REQ)
req.setsockopt(zmq.LINGER, 0)
req.connect(REQ_ENDPOINT)
time.sleep(2.0)  # let decide-core bind and initialize components

try:
    params = stepper_motor_pb2.SmParams(timeout_ms=args.run_ms)
    request(req, SET_PARAMETERS, decide_pb2.ComponentParams, "parameters", params)
    if not args.idle:
        state = stepper_motor_pb2.SmState(running=True, direction=True)
        request(req, CHANGE_STATE, decide_pb2.StateChange, "state", state)
        log(f"motor started for up to {args.run_ms} ms")
    watch_pubs(sub, args.delay)
    log("sending SIGINT")
    sig_time = time.monotonic()
    proc.send_signal(signal.SIGINT)
    while proc.poll() is None and time.monotonic() - sig_time < 20:
        watch_pubs(sub, 0.05)
    if proc.poll() is None:
        log("decide-core still running 20 s after SIGINT; killing it")
        proc.kill()
    code = proc.wait()
    log(f"decide-core exited with {code} after {time.monotonic() - sig_time:.3f} s")
    watch_pubs(sub, 0.2)
except BaseException:
    if proc.poll() is None:
        proc.kill()
    raise

print()
print("After exit, the PWM channels should read 0:")
for chip in ("pwmchip5", "pwmchip0"):
    base = Path("/sys/class/pwm") / chip
    if base.exists():
        for pwm in ("pwm0", "pwm1"):
            enable = base / pwm / "enable"
            value = enable.read_text().strip() if enable.exists() else "not exported"
            print(f"  {enable}: {value}")
        break
print("Check the motor lines with: sudo grep -A32 -E '^gpiochip[13]:' /sys/kernel/debug/gpio")
print("(gpioget would switch the lines to inputs; debugfs reads outputs as they are.)")
