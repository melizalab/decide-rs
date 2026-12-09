#!/usr/bin/env python3
"""Field check: decide-core leaves the sound card idle and closes it on SIGINT (#36).

Starts decide-core with the box's own components.yml, which must configure the
sound card (default component name audio-playback), and in each run:

- reports the card's stream state (/proc/asound/cardN/pcm0p/sub0/status) and
  the USB interrupt rate (musb in /proc/interrupts) while idle;
- with --mode play, plays a generated tone to the end and reports both again;
- with --mode interrupt, sends SIGINT partway through the tone;
- sends SIGINT, logs each published audio-playback state and how long
  shutdown took, and reports the stream state after exit and any new kernel
  messages about the oops (#36).

Expected with the fix: SETUP and almost no USB interrupts while idle, the
stream closed after exit, decide-core exits 0 within a second, and no kernel
messages. The tone is audible: don't run this with a bird in the box.

    python3 sound_shutdown_check.py --decide-core ./decide-core --py-crust ~/py_crust
    python3 sound_shutdown_check.py --decide-core ./decide-core --py-crust ~/py_crust --mode play
    python3 sound_shutdown_check.py --decide-core ./decide-core --py-crust ~/py_crust --mode interrupt --repeat 10

Needs pyzmq and protobuf, as py_crust does, and py_crust's generated protobuf
modules. Arguments after `--` are passed to decide-core.
"""
import argparse
import json
import math
import signal
import struct
import subprocess
import sys
import tempfile
import time
import wave
from pathlib import Path

p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
p.add_argument("--decide-core", default="decide-core", help="decide-core binary to run")
p.add_argument("--py-crust", default=str(Path.home() / "py_crust"), help="py_crust checkout")
p.add_argument("--component", default="audio-playback", help="sound card's name in components.yml")
p.add_argument("--card", type=int, default=1, help="ALSA card number (default 1, for plughw:1)")
p.add_argument("--mode", choices=["idle", "play", "interrupt"], default="idle",
               help="idle: stop without playing; play: play the tone to the end, then stop; "
                    "interrupt: stop partway through the tone")
p.add_argument("--repeat", type=int, default=1, help="number of runs")
p.add_argument("--tone-seconds", type=float, default=3.0, help="length of the test tone")
p.add_argument("--amplitude", type=float, default=0.1, help="tone amplitude, 0 to 1 (default 0.1)")
p.add_argument("--delay", type=float, default=1.0, help="seconds into the tone to send SIGINT (interrupt mode)")
p.add_argument("--irq-window", type=float, default=5.0, help="seconds to count USB interrupts")
p.add_argument("decide_args", nargs="*", help="extra decide-core arguments (after --)")
args = p.parse_args()

sys.path.insert(0, str(Path(args.py_crust) / "scripts" / "lib" / "generator_hex"))
import zmq  # noqa: E402
import decide_pb2  # noqa: E402
import sound_alsa_pb2  # noqa: E402

VERSION = b"DCDC01"
REQ_ENDPOINT = "tcp://127.0.0.1:7897"
PUB_ENDPOINT = "tcp://127.0.0.1:7898"
CHANGE_STATE, SET_PARAMETERS, GET_PARAMETERS = 0x00, 0x10, 0x11
STATUS = Path(f"/proc/asound/card{args.card}/pcm0p/sub0/status")
STIMULUS = "decide-sound-check"


def log(msg):
    print(f"[{time.monotonic() - T0:7.3f}] {msg}", flush=True)


def stream_state():
    try:
        text = STATUS.read_text()
    except OSError as e:
        return f"unreadable ({e.strerror})"
    for line in text.splitlines():
        if line.startswith("state:"):
            return line.split(":", 1)[1].strip()
    return text.strip()


def musb_interrupts():
    total = 0
    for line in Path("/proc/interrupts").read_text().splitlines():
        if "musb" in line:
            # "52:  <count per CPU>...  INTC  <hwirq> Level  musb-hdrc.1": counts come first
            for field in line.split()[1:]:
                if not field.isdigit():
                    break
                total += int(field)
    return total


def irq_rate(seconds):
    start = musb_interrupts()
    time.sleep(seconds)
    return (musb_interrupts() - start) / seconds


def request(sock, rtype, body=b""):
    sock.send_multipart([VERSION, rtype.to_bytes(2, "little"), body, args.component.encode()])
    if not sock.poll(5000):
        raise SystemExit("no reply from decide-core")
    *_, raw = sock.recv_multipart()
    reply = decide_pb2.Reply()
    reply.ParseFromString(raw)
    if reply.WhichOneof("result") == "error":
        raise SystemExit(f"decide-core refused the request: {reply.error}")
    return reply


def set_parameters(sock, params):
    body = decide_pb2.ComponentParams()
    body.parameters.Pack(params)
    request(sock, SET_PARAMETERS, body.SerializeToString())


def change_state(sock, state):
    body = decide_pb2.StateChange()
    body.state.Pack(state)
    request(sock, CHANGE_STATE, body.SerializeToString())


def get_parameters(sock):
    params = sound_alsa_pb2.SaParams()
    request(sock, GET_PARAMETERS).params.Unpack(params)
    return params


def watch_pubs(sub, seconds, until=None):
    """Log audio-playback states for up to `seconds`; return early when `until(state)` is true."""
    deadline = time.monotonic() + seconds
    while sub.poll(max(0, int((deadline - time.monotonic()) * 1000))):
        topic, raw = sub.recv_multipart()
        if topic.decode() != f"state/{args.component}":
            continue
        pub = decide_pb2.Pub()
        pub.ParseFromString(raw)
        state = sound_alsa_pb2.SaState()
        pub.state.Unpack(state)
        log(f"published: audio_id={state.audio_id} playback={state.playback} frame_count={state.frame_count}")
        if until and until(state):
            return True
    return False


def write_stimulus(folder, rate):
    """A tone and a stimulus config that names it, as sound_alsa imports them."""
    frames = int(args.tone_seconds * rate)
    peak = int(32767 * args.amplitude)
    with wave.open(str(folder / f"{STIMULUS}.wav"), "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(rate)
        w.writeframes(b"".join(struct.pack("<h", int(peak * math.sin(2 * math.pi * 1000 * i / rate)))
                               for i in range(frames)))
    config = folder / "stimuli.json"
    config.write_text(json.dumps({"stimulus_root": str(folder), "stimuli": [{"name": STIMULUS}]}))
    return config


def kernel_messages(since):
    try:
        out = subprocess.run(["journalctl", "-k", "-q", "--no-pager", "--since", f"@{since:.0f}"],
                             capture_output=True, text=True)
    except FileNotFoundError:
        return ["journalctl not found; check the kernel log by hand"]
    if out.returncode != 0:
        return [f"could not read the kernel log ({out.stderr.strip()}); check journalctl -k by hand"]
    pattern = ("Oops", "BUG", "Internal error", "musb", "snd_usb", "snd-usb")
    return [line for line in out.stdout.splitlines() if any(k in line for k in pattern)]


def run(number, stim_dir):
    started = time.time()
    proc = subprocess.Popen([args.decide_core, *args.decide_args])
    log(f"run {number}: started decide-core, pid {proc.pid}")
    ctx = zmq.Context()
    sub = ctx.socket(zmq.SUB)
    sub.setsockopt(zmq.LINGER, 0)
    sub.connect(PUB_ENDPOINT)
    sub.subscribe(b"")
    req = ctx.socket(zmq.REQ)
    req.setsockopt(zmq.LINGER, 0)
    req.connect(REQ_ENDPOINT)
    time.sleep(2.0)  # let decide-core bind and initialize components
    try:
        log(f"idle: stream {stream_state()}, musb {irq_rate(args.irq_window):.0f} irq/s")
        if args.mode != "idle":
            rate = get_parameters(req).sample_rate or 44100
            set_parameters(req, sound_alsa_pb2.SaParams(conf_path=str(write_stimulus(stim_dir, rate))))
            log(f"loaded a {args.tone_seconds:g} s tone at {rate} Hz")
            change_state(req, sound_alsa_pb2.SaState(audio_id=STIMULUS, playback=True))
            if args.mode == "play":
                if not watch_pubs(sub, args.tone_seconds + 5, until=lambda s: not s.playback):
                    log("no playback=False within the tone's length + 5 s")
                log(f"after playback: stream {stream_state()}, musb {irq_rate(args.irq_window):.0f} irq/s")
            else:
                watch_pubs(sub, args.delay)
                log(f"mid-playback: stream {stream_state()}")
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
    finally:
        ctx.destroy(linger=0)
    log(f"after exit: stream {stream_state()}")
    time.sleep(1.0)  # let the kernel log catch up
    messages = kernel_messages(started)
    for line in messages:
        log(f"kernel: {line}")
    if not messages:
        log("no kernel messages about the oops")
    return code == 0 and stream_state() == "closed" and not messages


T0 = time.monotonic()
with tempfile.TemporaryDirectory(prefix="sound-check-") as tmp:
    results = [run(n, Path(tmp)) for n in range(1, args.repeat + 1)]
print()
print(f"{sum(results)} of {len(results)} runs clean (exit 0, stream closed, no kernel messages)")
