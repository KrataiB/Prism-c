const std = @import("std");

pub fn build(b: *std.Build) void {
    const target = b.standardTargetOptions(.{});
    const optimize = b.standardOptimizeOption(.{});

    // Core protocol library: no sockets, no filesystem, no wall clock.
    const prism_mod = b.addModule("prism", .{
        .root_source_file = b.path("src/prism.zig"),
        .target = target,
        .optimize = optimize,
    });

    const lib = b.addLibrary(.{
        .name = "prism",
        .linkage = .static,
        .root_module = prism_mod,
        .version = .{ .major = 0, .minor = 2, .patch = 0 },
    });
    b.installArtifact(lib);

    // All unit tests live in test blocks next to the code they cover.
    const unit_tests = b.addTest(.{ .root_module = prism_mod });
    const run_unit_tests = b.addRunArtifact(unit_tests);

    const test_step = b.step("test", "Run all test suites");
    test_step.dependOn(&run_unit_tests.step);

    // POSIX adapter: the only module touching sockets, files and clocks.
    const posix_mod = b.addModule("prism-posix", .{
        .root_source_file = b.path("src/platform/posix/root.zig"),
        .target = target,
        .optimize = optimize,
        .imports = &.{.{ .name = "prism", .module = prism_mod }},
    });
    const posix_lib = b.addLibrary(.{
        .name = "prism-posix",
        .linkage = .static,
        .root_module = posix_mod,
    });
    b.installArtifact(posix_lib);

    // Real-socket integration test (not part of the pure protocol build).
    const udp_e2e = b.addTest(.{
        .root_module = b.createModule(.{
            .root_source_file = b.path("tests/integration/udp_e2e.zig"),
            .target = target,
            .optimize = optimize,
            .imports = &.{
                .{ .name = "prism", .module = prism_mod },
                .{ .name = "udp.zig", .module = b.createModule(.{
                    .root_source_file = b.path("src/platform/posix/udp.zig"),
                    .target = target,
                    .optimize = optimize,
                    .imports = &.{.{ .name = "prism", .module = prism_mod }},
                }) },
            },
        }),
    });
    const run_udp_e2e = b.addRunArtifact(udp_e2e);
    const integration_step = b.step("test-integration", "Run socket integration tests");
    integration_step.dependOn(&run_udp_e2e.step);

    // Demo CLI and benchmark: applications on top of the public API.
    const demo_exe = b.addExecutable(.{
        .name = "prism_demo",
        .root_module = b.createModule(.{
            .root_source_file = b.path("apps/prism_demo.zig"),
            .target = target,
            .optimize = optimize,
            .imports = &.{
                .{ .name = "prism", .module = prism_mod },
                .{ .name = "posix", .module = posix_mod },
            },
        }),
    });
    b.installArtifact(demo_exe);
    const run_demo = b.addRunArtifact(demo_exe);
    run_demo.addPassthruArgs();
    b.step("demo", "Run the demo CLI").dependOn(&run_demo.step);

    const bench_exe = b.addExecutable(.{
        .name = "prism_bench",
        .root_module = b.createModule(.{
            .root_source_file = b.path("benchmarks/bench_prism.zig"),
            .target = target,
            .optimize = optimize,
            .imports = &.{.{ .name = "prism", .module = prism_mod }},
        }),
    });
    b.installArtifact(bench_exe);
    const run_bench = b.addRunArtifact(bench_exe);
    run_bench.addPassthruArgs();
    b.step("bench", "Run the micro-benchmarks").dependOn(&run_bench.step);

    // Noise interop vector emitter, feeding the independent Python verifier:
    //   zig build noise-vector -- <1..4>
    const noise_vector = b.addExecutable(.{
        .name = "noise_vector",
        .root_module = b.createModule(.{
            .root_source_file = b.path("tests/support/noise_vector.zig"),
            .target = target,
            .optimize = optimize,
            .imports = &.{.{ .name = "prism", .module = prism_mod }},
        }),
    });
    b.installArtifact(noise_vector);
    const run_noise_vector = b.addRunArtifact(noise_vector);
    run_noise_vector.addPassthruArgs();
    b.step("noise-vector", "Emit the Noise interop vector for one suite").dependOn(&run_noise_vector.step);
}
