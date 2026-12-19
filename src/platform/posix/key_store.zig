//! POSIX key-file adapter (port of src/platform/posix/key_store.c).
//!
//! Identity files hold exactly 32 raw private-key bytes. Writes are atomic
//! (temporary file in the same directory, fsync, rename) and refuse to
//! overwrite an existing identity accidentally: the caller must pass
//! `overwrite = true` explicitly. On failure the existing file is preserved.

const std = @import("std");
const prism = @import("prism");

pub const Status = prism.types.Status;

pub const key_len = 32;

/// Saves `key` to `path` with mode 0600. Returns error.State when the file
/// already exists and `overwrite` is false; error.Io on any OS failure, in
/// which case the previous file (if any) is untouched.
pub fn save(io: std.Io, path: []const u8, key: *const [key_len]u8, overwrite: bool) Status!void {
    if (!overwrite) {
        if (std.Io.Dir.cwd().access(io, path, .{})) |_| {
            return error.State;
        } else |err| switch (err) {
            error.FileNotFound => {},
            else => return error.Io,
        }
    }
    const dir_path = std.fs.path.dirname(path) orelse ".";
    const base = std.fs.path.basename(path);
    var dir = try std.Io.Dir.openDirAbsolute(io, try std.fs.path.resolve(io, &[_][]const u8{dir_path}), .{});
    defer dir.close(io);

    var tmp_name: [std.fs.max_name_bytes]u8 = undefined;
    const tmp = try std.fmt.bufPrint(&tmp_name, ".{s}.tmp", .{base});
    {
        var file = try dir.createFile(io, tmp, .{
            .truncate = true,
            .mode = 0o600,
        });
        defer file.close(io);
        try file.writeStreamingAll(io, key);
        try file.sync(io);
    }
    try dir.rename(tmp, base);
    try dir.sync(io);
}

/// Loads exactly 32 key bytes from `path` into `key`. Returns error.Invalid
/// when the file holds any other length; `key` is unchanged on error.
pub fn load(io: std.Io, path: []const u8, key: *[key_len]u8) Status!void {
    const file_path = std.fs.path.resolve(io, &[_][]const u8{path}) catch return error.Io;
    var file = std.Io.Dir.openFileAbsolute(io, file_path, .{}) catch return error.Io;
    defer file.close(io);
    const stat = file.stat(io) catch return error.Io;
    if (stat.size != key_len) return error.Invalid;
    const n = file.readPositionalAll(io, key, 0) catch return error.Io;
    if (n != key_len) return error.Io;
}
