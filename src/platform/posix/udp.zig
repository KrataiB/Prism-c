//! POSIX UDP adapter (port of src/platform/posix/udp.c). This is the only
//! place in the Zig tree that touches sockets.
//!
//! Uses std.Io.net (Zig 0.17 socket API) so no raw fds or sockaddr layouts
//! leak to callers; timeouts go through the Io implementation. Errors are
//! reported with the shared Status registry.

const std = @import("std");
const prism = @import("prism");

pub const Status = prism.types.Status;
pub const PeerAddr = prism.types.PeerAddr;

pub const default_rcvbuf_bytes: usize = 4 * 1024 * 1024; // Section 7.8, 8.11

/// Monotonic nanoseconds from the Io implementation (protocol code never
/// reads a clock itself).
pub fn monotonicNs(io: std.Io) u64 {
    const ts = std.Io.Clock.awake.now(io);
    return @intCast(ts.nanoseconds);
}

/// A bound UDP socket. Single-thread owned; `close` is idempotent.
pub const Socket = struct {
    io: std.Io,
    inner: std.Io.net.Socket,

    /// Binds an IPv4 or IPv6 datagram socket. `port` 0 picks an ephemeral
    /// port; `bind_ip` null binds the wildcard address. `rcvbuf_bytes` raises
    /// SO_RCVBUF to that size (Section 7.8 recommends 4 MB) so a burst of one
    /// frame's datagrams is not dropped during scheduling; failure is not
    /// fatal because the kernel default still works at lower loss tolerance.
    pub fn open(
        io: std.Io,
        bind_ip: ?[]const u8,
        port: u16,
        ipv6: bool,
        rcvbuf_bytes: usize,
    ) Status!Socket {
        const addr = if (ipv6)
            std.Io.net.IpAddress.parseIp6(if (bind_ip) |ip| ip else "::", port) catch return error.Io
        else
            std.Io.net.IpAddress.parseIp4(if (bind_ip) |ip| ip else "0.0.0.0", port) catch return error.Io;
        const sock = std.Io.net.IpAddress.bind(&addr, io, .{ .mode = .dgram }) catch return error.Io;
        if (rcvbuf_bytes > 0) {
            const val: std.posix.socket_t = @intCast(rcvbuf_bytes);
            std.posix.setsockopt(sock.handle, std.posix.SOL.SOCKET, std.posix.SO.RCVBUF, std.mem.asBytes(&val)) catch {};
        }
        return .{ .io = io, .inner = sock };
    }

    pub fn close(self: *Socket) void {
        self.inner.close(self.io);
    }

    pub fn localPort(self: *const Socket) Status!u16 {
        return self.inner.address.getPort();
    }

    /// Sends one datagram.
    pub fn send(self: *const Socket, dst: Address, buf: []const u8) Status!void {
        self.inner.send(self.io, &dst.inner, buf) catch return error.Io;
    }

    /// Receives one datagram. With `timeout_ms` set, waits at most that long
    /// and returns null on timeout. The returned data points into `buf`,
    /// which the caller owns.
    pub fn receiveTimeout(
        self: *const Socket,
        buf: []u8,
        timeout_ms: ?u32,
    ) Status!?Received {
        const timeout: std.Io.Timeout = if (timeout_ms) |ms|
            .{ .duration = .{
                .raw = std.Io.Duration.fromNanoseconds(@as(i96, ms) * std.time.ns_per_ms),
                .clock = .awake,
            } }
        else
            .none;
        const msg = self.inner.receiveTimeout(self.io, buf, timeout) catch |err| switch (err) {
            error.Timeout => return null,
            else => return error.Io,
        };
        return .{ .data = msg.data, .from = .{ .inner = msg.from } };
    }
};

/// Receives one datagram: payload borrowed from the caller's buffer plus the
/// sender address.
pub const Received = struct {
    data: []u8,
    from: Address,
};

/// A socket address. Wraps std.Io.net.IpAddress so callers never touch
/// address layouts; `peer` gives the protocol's binary form.
pub const Address = struct {
    inner: std.Io.net.IpAddress,

    pub fn parseIpv4(ip: []const u8, port_num: u16) Status!Address {
        return .{ .inner = std.Io.net.IpAddress.parseIp4(ip, port_num) catch return error.Invalid };
    }

    pub fn parseIpv6(ip: []const u8, port_num: u16) Status!Address {
        return .{ .inner = std.Io.net.IpAddress.parseIp6(ip, port_num) catch return error.Invalid };
    }

    pub fn port(self: *const Address) u16 {
        return self.inner.getPort();
    }

    pub fn peer(self: *const Address) PeerAddr {
        var out: PeerAddr = .{};
        switch (self.inner) {
            .ip4 => |a| {
                @memcpy(out.ip[0..4], &a.bytes);
                out.ip_len = 4;
                out.port = a.port;
            },
            .ip6 => |a| {
                @memcpy(out.ip[0..16], &a.bytes);
                out.ip_len = 16;
                out.port = a.port;
            },
        }
        return out;
    }
};
