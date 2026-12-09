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

Debugfs and gpioinfo show no value for a line nobody holds, and gpioget would
make it an input. To see what the motor lines are doing after exit, read the
GPIO bank registers instead (root only, read-only):

    sudo python3 stepper_shutdown_check.py --lines-only
"""
import argparse
import ctypes
import mmap
import os
import signal
import subprocess
import sys
import time
from pathlib import Path

p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
p.add_argument("--decide-core", default="decide-core", help="decide-core binary to run")
p.add_argument("--py-crust", default=str(Path.home() / "py_crust"), help="py_crust checkout")
p.add_argument("--component", default="stepper-motor", help="stepper motor's name in components.yml")
p.add_argument("--idle", action="store_true", help="do not start the motor")
p.add_argument("--run-ms", type=int, default=10000, help="motor timeout_ms to set (default 10000)")
p.add_argument("--delay", type=float, default=1.0, help="seconds between motor start and SIGINT")
p.add_argument("--lines", default="gpiochip1:13,12 gpiochip3:19,21",
               help="motor lines as chip:offset,... (motor1_offsets and motor3_offsets)")
p.add_argument("--lines-only", action="store_true",
               help="only read the motor lines' registers (needs root), then exit")
p.add_argument("decide_args", nargs="*", help="extra decide-core arguments (after --)")
args = p.parse_args()

# AM335x GPIO bank registers (TRM section 25.4)
GPIO_OE, GPIO_DATAIN, GPIO_DATAOUT = 0x134, 0x138, 0x13C


def read_lines():
    """Print each motor line's direction and level from its bank's registers, changing nothing."""
    try:
        fd = os.open("/dev/mem", os.O_RDWR | os.O_SYNC)
    except PermissionError:
        print("  reading the GPIO registers needs root: sudo python3 stepper_shutdown_check.py --lines-only")
        return
    try:
        for item in args.lines.split():
            chip, offsets = item.split(":")
            # /sys/bus/gpio/devices/gpiochip1 resolves to .../4804c000.gpio/gpiochip1
            bank = Path(os.path.realpath(f"/sys/bus/gpio/devices/{chip}")).parent.name
            base = int(bank.split(".")[0], 16)
            mem = mmap.mmap(fd, mmap.PAGESIZE, mmap.MAP_SHARED, mmap.PROT_READ | mmap.PROT_WRITE, offset=base)
            # aligned 32-bit loads; nothing is written
            oe, din, dout = (ctypes.c_uint32.from_buffer(mem, r).value for r in (GPIO_OE, GPIO_DATAIN, GPIO_DATAOUT))
            for n in offsets.split(","):
                bit = 1 << int(n)
                direction = "input" if oe & bit else "output"
                print(f"  {chip} line {n:>2}: {direction:6}  pin {int(bool(din & bit))}  output latch {int(bool(dout & bit))}")
            mem.close()
    finally:
        os.close(fd)


if args.lines_only:
    print(f"Motor lines ({args.lines}):")
    read_lines()
    sys.exit()

import zmq  # noqa: E402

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
print(f"Motor lines ({args.lines}):")
read_lines()
