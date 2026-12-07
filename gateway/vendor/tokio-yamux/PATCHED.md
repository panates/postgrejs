# tokio-yamux 0.3.21, patched

This is the published tokio-yamux 0.3.21 from crates.io, with one fix. The workspace builds it in
place of the published crate through `[patch.crates-io]` in `gateway/Cargo.toml`. Upstream is
`yamux/` in [nervosnetwork/tentacle](https://github.com/nervosnetwork/tentacle) (MIT, `LICENSE`
here). `rustfmt.toml` is the copy upstream formats with.

## What it fixes

The published session hands each stream its frames through a channel of 8. When the channel is
full because nobody reads that stream, the session keeps the frame and stops reading the
connection until the stream takes it, so that the stream's frames stay in order. That stops every
other stream of the session as well. In the gateway one tunnel carries every login to an agent,
so one PostgreSQL connection that is slow to read a COPY held up every other login on that agent
and the control stream's pings too.

## What changed

Only `src/session.rs`; `../tokio-yamux.patch` is the whole diff, with upstream's paths.

- A frame for a stream whose channel is full waits in the session, in a queue of that stream,
  and the session goes on reading the connection. The waiting frames go to the stream as its
  channel has room again.
- What waits is bounded without stopping the session:
  - Data: the session keeps the window each stream has given the remote (the initial 256 KiB,
    minus each data frame, plus each window update the stream sends). A remote that keeps to the
    protocol never sends more, so the waiting data of a stream is never more than its window.
    Data over it resets that stream and leaves the session running. Waiting data frames without
    flags are merged, so data split into many small frames waits as one frame.
  - Window updates without flags wait as one sum.
  - Frames with flags wait as they are, at most 8 per stream; one more resets the stream.
  - Empty frames without flags are dropped, as they change nothing in a stream.
- `test_backpressure_read_pending_frames`, which asserted the old behaviour, is replaced by
  `test_unread_stream_does_not_stall_the_others`, `test_data_over_the_window_resets_the_stream`
  and `test_small_frames_for_an_unread_stream_wait_merged`. The first two fail on the published
  crate; the third reads the session's new fields.

The wire format is unchanged, so a patched side and an unpatched side talk as before; only the
receiving side behaves differently.

## Upgrading tokio-yamux

Raising `tokio-yamux = "0.3.21"` in `gateway/Cargo.toml` past this copy's version leaves the
patch unused: Cargo takes the published crate and only warns that the patch was not used. The
fix is then gone, and `keeps_a_tunnel_flowing_past_a_stream_the_agent_stops_reading` fails. To
upgrade, apply `../tokio-yamux.patch` to the new version's source and replace this directory with
the result.

## When it can go

When a tokio-yamux release no longer stops the session for one full stream. Then drop this
directory, `../tokio-yamux.patch` and the `[patch.crates-io]` entry, and run
`keeps_a_tunnel_flowing_past_a_stream_the_agent_stops_reading` in `crates/core/tests/tunnel.rs`,
which checks exactly this.
