//! Shapes: a fixture with every declaration the extractor reports.
const std = @import("std");
const Allocator = std.mem.Allocator;

/// The most sides of a "shape".
pub const max_sides: u32 = 0x1_0;
pub var counter: usize = 0;
threadlocal var scratch: [64]u8 = undefined;

name: []const u8,
sides: u32 = 4,

pub const Point = struct {
    x: f32,
    y: f32 = 1.5e-3,

    pub const origin: Point = .{ .x = 0, .y = 0 };

    pub fn init(x: f32, y: f32) Point {
        return .{ .x = x, .y = y };
    }

    /// Distance to "other".
    pub inline fn distance(self: Point, other: Point) f32 {
        const dx = self.x - other.x;
        return @sqrt(dx * dx);
    }
};

const Color = enum(u8) {
    red,
    green = 2,
    @"dark blue",
    _,

    fn isWarm(self: Color) bool {
        return self == .red;
    }
};

pub const Shape = union(enum) {
    circle: struct { radius: f32 },
    rect: Point,
    none,

    const Self = @This();

    pub fn area(self: *const Self) DrawError!f32 {
        return switch (self.*) {
            .circle => |c| c.radius * c.radius,
            .rect => |p| p.x * p.y,
            .none => error.Empty,
        };
    }
};

pub const DrawError = error{ Empty, @"not ready" } || Allocator.Error;

const Handle = opaque {
    extern fn handle_close(h: *Handle) void;
};

pub const Header = extern struct { magic: [4]u8, flags: packed struct(u8) { a: bool, rest: u7 } };

pub fn List(comptime T: type) type {
    return struct {
        items: []T,
        allocator: Allocator,

        const Self = @This();
        pub const Node = struct { value: T, next: ?*Node };

        pub fn push(self: *Self, item: T) !void {
            _ = self;
            _ = item;
        }
    };
}

const impl = switch (@import("builtin").os.tag) {
    .linux => struct {
        fn now() u64 {
            return 1;
        }
    },
    else => struct {
        fn now() u64 {
            return 2;
        }
    },
};

extern "c" fn write(fd: c_int, buf: [*]const u8, len: usize) isize;

export fn entry() callconv(.C) void {}

const usage =
    \\usage: shapes "file" { 'x
    \\  // not a comment
;

comptime {
    _ = entry;
}

fn parse(text: []const u8) error{Bad}!u8 {
    if (text[0] == '"' or text[0] == '\'' or text[0] == '{') return error.Bad;
    return text[0..text.len][0];
}

test "distance is \"zero\"" {
    try std.testing.expect(Point.origin.distance(Point.origin) == 0);
}

test parse {
    _ = try parse("}");
}

test {
    std.testing.refAllDecls(@This());
}
