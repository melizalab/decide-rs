
This document specifies the protocols used by the *decide* operant control
software to manipulate experimental state and broadcast state changes.

-   Name: 3/decide
-   Editor: Dan Meliza (dan at meliza.org)
-   Version: 2.0
-   State:  deployed
-   URL: <https://meliza.org/spec:3/decide-ctrl/>

## Goals and framework

Automated operant behavioral experiments involve the following processes:

1. Physical control of operant apparatus, including sound playback for stimulus
   presentation.
2. Sequencing and control of experimental trials. For example, a typical trial
   comprises presentation of one or more stimuli, detection of correct and
   incorrect responses, and provision of positive and negative feedback. In
   addition, trials may be structured into blocks with varying experimental
   conditions.
3. Logging of apparatus state changes.
4. Interfaces to monitor and manipulate the apparatus and experimental progress,
   including starting and stopping experiments.

In *decide*, these processes are implemented in programs that may be distributed
over multiple computers. The apparatus control processes run on small embedded
computers that interface directly with operant hardware through general-purpose
input-output (GPIO) lines or local buses like I2C. Each of these hardware `components` has a unique identifier.

This protocol defines how an experimental control programs (`client`)
communicates with an apparatus control process (`controller`). There are two
kinds of information flow.

To request information about the capabilities and configuration of the
`controller` or changes to the state of a `component`, the `client` sends a
message through a synchronous request-reply (REQ-REP) channel. The `controller`
replies to each request with an acknowledgement, the requested information, or
with an error message.

When the state of a `component` changes, either as the result of a request or an
action by the experimental subject, the `controller` sends this information to the
`client` through an asynchronous PUB-SUB channel.

## Messages

The protocols described here are intended to be as independent of the wire
protocol as possible, but the current implementation uses
[zeromq](https://zeromq.org), with an asynchronous PUB channel and a synchronous
REQ channel.

Current temporary ports:

- request port 7897
- publish port 7898

### Discovery

A `controller` may announce itself with the [Simple Service Discovery
Protocol](https://datatracker.ietf.org/doc/html/draft-cai-ssdp-v1-03) (SSDP), so
that `clients` and monitors can find it without a fixed list of addresses. The
`controller` uses the service type `meliza.org:decide` and the unique service
name `uuid:<MAC address of its network interface>`. Clients connect to the
request and publish ports on the address the announcement came from.

- The `controller` multicasts `ssdp:alive` notifications to
  239.255.255.250:1900 at regular intervals. The `Cache-Control: max-age` header
  is more than twice the interval, so one lost notification does not make the
  `controller` appear to have stopped.
- It answers `M-SEARCH` requests with `MAN: "ssdp:discover"` and `ST:
  meliza.org:decide` or `ST: ssdp:all` with a unicast `HTTP/1.1 200 OK`.
- `ssdp:alive` notifications and search replies carry two headers to help
  people find the `controller`: `HOSTNAME`, the name of its host, and `SERVER`,
  in the UPnP form `OS/version UPnP/1.1 decide-core/version`, where the version
  includes the commit the controller was built from (for example
  `decide-core/1.1.0+5c195bb`). Monitors should key on the USN, which is
  unique and stable, and use these headers only for display.
- When it shuts down cleanly, it multicasts `ssdp:byebye`. When it fails, it
  sends nothing. Its announcement then expires, and monitors should treat the
  `controller` as failed.

### PUB channel

PUB messages are sent asynchronously and do not require a response. In zeromq, PUB messages have *topics*, and subscribers can specify which messages to receive based on `topic`. In this protocol, messages are given the following PUB topics:

#### State changes

Changes to the state of a component are published under the topic `state/name`, where `name` is the name of the component. All components have unique names. The payload of the message comprises a [protocol buffer](https://developers.google.com/protocol-buffers/) with the following specification:

``` protocol-buffer
message Pub {
  google.protobuf.Timestamp time = 1;
  google.protobuf.Any state = 2;
}
```

`time` is when the component reported the change, with the full resolution of the controller's clock. State changes from all components are published in the order they were reported. When the `controller` shuts down, it publishes the changes that components report while shutting down before it closes the PUB socket.

#### Log messages

Operational messages are published under the topic `log/level`, where `level` is one of the following values: `error`, `warning`, `info`, or `debug`. The payload of the message must comprise a UTF-8 encoded string with the cause of the logging event.

### REQ messages

REQ messages use a synchronous request-reply pattern. The client initiates each exchange and must not send an additional request until it receives a reply.

A request consists of the following zmq frames:

- Frame 0: Empty (zero bytes, invisible to REQ application)
- Frame 1: "DCDC01" (six bytes, representing decide/control v0.1)
- Frame 2: Request type (one byte, see below)
- Frame 3: Request body (message type dependent)
- Frame 4: Component name (UTF-8 encoded, frame only required by some request types)

#### Change state (0x00)

Requests that the state of the component specified in frame 4 be set to the state given in the request body. The request body should be a `StateChange` protocol buffer. Controller will reply with error if the component does not exist or the request was badly formed, and with OK otherwise. Note that the actual state change will be broadcast on the PUB channel.

#### Get component's current state (0x01)

Requests that the controller reply with the state of the component specified in frame 4. The
request body should be empty.

#### Reset state (0x02)

Requests that the state of the component specified in frame 4 be reset to its default value. The request body should be empty. Controller will reply with error if the component does not exist or the request was badly formed, and with OK otherwise. Note that the actual state change will be broadcast on the PUB channel.

#### Set parameters (0x10)

Requests that the parameters of the component specified in frame 4 be set to the state given in the
request body. The request body should be a `ComponentParams` protocol buffer.

#### Get component parameters (0x11)

Requests that the controller reply with the parameters of the component specified in frame 4. The
request body should be empty.

#### Reserved (0x12)

Formerly "Shutdown component". This code must not be reused. The controller replies with an error.

#### Lock controller (0x20)

Request a lock on the controller. If no other experiment currently has a lock, the lock will be
granted. Otherwise, the controller will reply with an error. Note that experiments can still interact with the controller without having lock. Experiments should require that they have a lock on the controller if they will be the primary client sending commands to the controller in order to prevent conflicting experiments from running simultaneously. The request body should be a `Config` protocol buffer, which contains the SHA3 hash of the `components.yml` file used for the controller's configuration.

#### Unlock controller (0x21)

Unlock the controller. The request body should be empty.

#### Reserved (0x22)

Formerly "Shutdown". This code must not be reused. The controller replies with an error. Clients cannot stop the controller; it is started and stopped by the host, for example through its service manager.

### REP messages

For each REQ message, the `controller` must respond with a REP consisting of the following zmq frames:

- Frame 0: Empty (zero bytes, invisible to REQ application)
- Frame 1: Reply body (`Reply` protocol buffer)

```protocol-buffer
/* These are the reply types */
message Reply {
  oneof result {
    // For state_change, state_reset, lock_expt, unlock_expt:
    // indicates the request was correctly formed and was acted on
    google.protobuf.Empty ok = 2;
    // indicates an error with the request, contents give the cause
    string error = 3;
    // reply to get_parameters
    google.protobuf.Any params = 19;
    // reply to get_state
    google.protobuf.Any state = 20
  }
}
```
