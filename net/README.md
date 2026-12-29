# xnuil-net

A small TCP/IP stack in Rust, written to learn how networks work. It goes from
Ethernet frames up to TCP connections. It is `no_std` and has no dependencies.

It will be the network stack of the [xnuil](../README.md) kernel. For now it
runs on Linux, over a TAP device: a fake network card with a program on the
other side of the cable.

## Run the example

`hello_server` is a TCP server at `10.0.0.2:7777`. It answers `hello` with
`world`.

```sh
just tap-up               # create the TAP device (uses sudo)
just tap                  # run the server
```

Then, from another terminal:

```sh
ping 10.0.0.2
ncat 10.0.0.2 7777        # type hello
```

The server logs every frame:

```
0.517  in   TCP   10.0.0.1:43038 > 10.0.0.2:7777  SYN  seq=2649469202 win=64240
0.517  out  TCP   10.0.0.2:7777 > 10.0.0.1:43038  SYN ACK  seq=365369248 ack=2649469203 win=1024
```

`just tap 20` loses 20% of the frames in each direction, to see the
retransmissions. `just tap-down` removes the TAP device, and `just test-net`
runs the tests.

## Use it

Implement `Device` for your network card: its MAC, and how to send and receive a
frame. Then run this in a loop:

```rust
if let Some(len) = device.receive(&mut buf)
    && let Some(frame) = EthernetFrame::parse(&buf[..len])
{
    stack.handle(&frame, now, &mut device)?;
}
for connection in stack.connections() {
    // read with `received` and `consume`, answer with `send` and `close`
}
stack.send_pending(now, &mut device)?;
```

The library never reads a clock, so you pass the time in as `now`. Call
`send_pending` every few milliseconds even if no frame arrived, because it also
runs the timers.

## Reading the code

From the bottom up:

| File | What it does |
|---|---|
| `src/device.rs` | The `Device` trait |
| `src/ethernet.rs` | Ethernet frames |
| `src/arp.rs` | ARP packets |
| `src/arp_table.rs` | Remembers which MAC each IP has |
| `src/checksum.rs` | The checksum that IPv4, ICMP and TCP use |
| `src/ipv4.rs` | IPv4 packets, and when to use the gateway |
| `src/icmp.rs` | Ping |
| `src/tcp.rs` | TCP segments |
| `src/buffer.rs` | The queue for the bytes of a connection |
| `src/rtt.rs` | How long to wait before sending again |
| `src/connection.rs` | One TCP connection: its state, data, timers and close |
| `src/stack.rs` | Puts it all together |
| `src/summary.rs` | Describes a frame in one line, for the logs |
| `examples/hello_server/` | The server, and the TAP device |

## What is missing

- IPv6 and UDP.
- IPv4 fragments. They are dropped.
- Opening a connection. It can only accept them, on one port and 8 at a time.
- TCP options, and congestion control.
- Keeping TCP segments that arrive out of order. The other side has to send them
  again.
- Keepalive. A client that vanishes while idle keeps its place.

## References

- [RFC 826](https://www.rfc-editor.org/rfc/rfc826): ARP
- [RFC 791](https://www.rfc-editor.org/rfc/rfc791): IPv4
- [RFC 792](https://www.rfc-editor.org/rfc/rfc792): ICMP
- [RFC 1071](https://www.rfc-editor.org/rfc/rfc1071): the checksum
- [RFC 9293](https://www.rfc-editor.org/rfc/rfc9293): TCP
- [RFC 6298](https://www.rfc-editor.org/rfc/rfc6298): the retransmission timer
- [RFC 6528](https://www.rfc-editor.org/rfc/rfc6528): the first sequence number
