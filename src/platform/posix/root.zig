//! POSIX adapter root (module `prism-posix`). Applications using sockets or
//! key files import this module; protocol code never does.

pub const udp = @import("udp.zig");
pub const key_store = @import("key_store.zig");

test {
    @import("std").testing.refAllDecls(@This());
}
