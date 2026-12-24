"""Independent timing traces for the Actions measurement harness."""
from contextlib import redirect_stdout
from io import StringIO
import json
from pathlib import Path
import runpy
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest

summarize = runpy.run_path(str(Path(__file__).with_name("qualify.py")))["summarize"]


comparison = runpy.run_path(str(Path(__file__).with_name("compare-endpoints.py")))
compare = comparison["compare"]
paired = comparison["paired"]


class Measurements(unittest.TestCase):
    def setUp(self):
        private = TemporaryDirectory()
        self.addCleanup(private.cleanup)
        self.root = Path(private.name)
        self.args = SimpleNamespace(
            binary=Path(__file__), frames=3, streams=1, loss=0, skew_us=100,
            mode="studio", viewers=1, profile="performance", role="rx", gate=True, rollover=False, connected_udp=False,
            link="default", scene="bars", frame_path="packed", studio_interleaving=False, fragment_bytes=1390,
        )
        with (self.root / "tx.trace").open("w") as output:
            for index in range(123):
                at = index * 1_000_000_000 // 60
                print("T", index, at, 0, 300000, 500000, 0, 20, 0, file=output)
            print("S 20000 20000000 20000000", file=output)

    def measure(self, records, viewer=0):
        if self.args.mode=="studio":
            records="".join(line+" 1000\n" for line in records.splitlines())
        (self.root / "rx.trace").write_text(
            records + "L 0 0 2 0\nS 10000 20000000 20000000\n"
        )
        with redirect_stdout(StringIO()) as out:
            failures = summarize(self.root, self.args, viewer=viewer)
        return json.loads(out.getvalue()), failures

    def fanout_trace(self):
        self.args.viewers = 4
        with (self.root / "tx.trace").open("w") as output:
            for index in range(123):
                at = index * 1_000_000_000 // 60
                print("V", index, at, 0, 500000, 0, "300000 210 0 20 310000 220 1 50",
                      "320000 230 2 10 305000 215 0 30", file=output)
            print("S 20000 20000000 20000000", file=output)

    def test_fanout_uses_each_viewers_counters_and_shared_capture(self):
        self.fanout_trace()
        records = "R 120 2002000000 1 0\nR 121 2020666666 1 0\nR 122 2039333333 1 0\n"
        first, clean = self.measure(records)
        third, over = self.measure(records, viewer=2)
        self.assertEqual((clean, over), ([], ["bandwidth"]))
        self.assertEqual(first["sdk_us"], third["sdk_us"])
        self.assertEqual((first["media_mbps"], third["media_mbps"]), (144, 153.6))
        self.assertEqual((first["media_packets"], third["media_packets"]), (630, 690))
        self.assertEqual((first["injected_drops"], third["injected_drops"]), (0, 6))
        self.assertEqual((first["max_jitter_us"], third["max_jitter_us"]), (20, 10))
        self.assertEqual(first["publisher_mbps"], 592.8)
        self.assertEqual(first["publisher_mbps"], third["publisher_mbps"])

    def test_fanout_rejects_ambiguous_or_incomplete_counters(self):
        self.args.viewers = 4
        with self.assertRaises(RuntimeError):
            self.measure("")
        self.fanout_trace()
        with self.assertRaises(RuntimeError):
            self.measure("", viewer=4)
        path = self.root / "tx.trace"
        for invalid in ("", "305000 215 0 -1", "305000 215 0 30 0"):
            self.fanout_trace()
            path.write_text(path.read_text().replace("305000 215 0 30", invalid, 1))
            with self.assertRaises(RuntimeError):
                self.measure("")

    def test_impairment_only_changes_video(self):
        relay = summarize.__globals__["Impairment"]("burst")
        self.addCleanup(relay.sock.close)
        packet = b"P2" + bytes([0x10]) + bytes(21)
        self.assertEqual(relay.delay(b"P2" + bytes([0x60]) + bytes(21)), 0)
        self.assertEqual(sum(relay.delay(packet) < 0 for _ in range(1000)), 10)
        relay.kind = "reorder"
        self.assertEqual(sum(relay.delay(packet) > 0 for _ in range(100)), 5)
        relay.kind = "jitter"
        delays = {relay.delay(packet) for _ in range(300)}
        self.assertEqual((min(delays), max(delays)), (0, 0.002))

    def test_audio_relay_only_delays_first_audio_fragments(self):
        relay = summarize.__globals__["Impairment"]("audio-reorder")
        self.addCleanup(relay.sock.close)
        # AUDIO = 8, a sequence of 10, strip zero, fragment zero.
        first = bytes.fromhex("5032 8300 01234567 0000000a 00003a98 0000 056e 00000c80")
        second = first[:16] + b"\\x00\\x01" + first[18:]
        for kind in ("audio-reorder", "audio-jitter"):
            relay.kind = kind
            for message in (0x13, 0x23, 0x33, 0x63):
                self.assertEqual(relay.delay(first[:2] + bytes([message]) + first[3:]), 0)
            self.assertEqual(relay.delay(first[:23]), 0)
            self.assertEqual(relay.delay(second), 0)
            self.assertEqual(relay.delay(first), .001 if kind == "audio-reorder" else .022)
        self.assertEqual(relay.delay(first[:11] + b"\\x0b" + first[12:]), 0)
        self.assertEqual(relay.affected, 2)

    def test_audio_wait_counts_against_playout_deadline(self):
        (self.root / "rx.trace").write_text(
            "R 120 2002000000 1 0 2000 2000\n"
            "R 121 2020666666 1 0 1000 0\n"
            "R 122 2039333333 1 0 11000 11000\n"
            "L 0 0 2 0\nS 10000 20000000 20000000\n"
        )
        with redirect_stdout(StringIO()) as out:
            failures = summarize(self.root, self.args)
        metrics = json.loads(out.getvalue())
        self.assertEqual(metrics["sdk_us"], [4100, 6100, 6100])
        self.assertEqual(metrics["audio_late_frames"], 2)
        self.assertEqual(metrics["audio_late_p99_us"], 11000)
        self.assertEqual(metrics["scheduled_p99_us"], 17100)
        self.assertEqual(metrics["missed"], 1)
        self.assertEqual(failures, ["throughput", "deadlines"])

    def test_clean(self):
        result, failures = self.measure(
            "R 120 2002000000 500000 0\nR 121 2020666666 500000 1\nR 122 2039333333 500000 0\n"
        )
        self.assertEqual(failures, [])
        self.assertEqual(result["sdk_us"], [4100, 6100, 6100])
        self.assertEqual(result["repaired_strips"], 1)
        self.assertEqual(result["media_mbps"], 144)
        self.assertAlmostEqual(result["cpu_cores"], 0.6)
        self.assertEqual(result["start_lag_us"], [0, 0, 0])
        self.assertEqual(result["failed_gates"], [])
        self.assertEqual((result["link_mbps"], result["pacing_mbps"]), (1000, 800))
        self.assertEqual(result["scene"], "bars")
        self.assertEqual(result["frame_path"], "packed")
        self.assertFalse(result["studio_interleaving"])
        self.assertEqual(result["fragment_bytes"], 1390)

    def test_rollover_requires_both_completed_transitions_and_audio_at_wrap(self):
        self.args.rollover = True
        self.args.frames = 12
        self.args.gate = False
        folder = self.root
        with (folder / "tx.trace").open("w") as tx:
            for index in range(132):
                print("T", index, index * 1_000_000_000 // 60, 0, 300000, 500000, 0, 20, 0, file=tx)
            print("S 20000 20000000 20000000", file=tx)
        records = []
        for index in range(120, 132):
            at = index * 1_000_000_000 // 60 + 4000000
            records.append(f"R {index} {at} 500000 0 1000 0")
            if index in (124, 130):
                records.append(f"K {index - 1} {index} 16000")
        original = "\n".join([*records, "L 0 0 12 2", "S 10000 20000000 20000000", ""])

        def trial(trace):
            (folder / "rx.trace").write_text(trace)
            with redirect_stdout(StringIO()) as out:
                errors = summarize(folder, self.args)
            return json.loads(out.getvalue()), errors

        result, errors = trial(original)
        self.assertEqual(errors, [])
        self.assertEqual(result["rotation_us"], [16000, 16000])
        self.assertEqual(result["wrap_audio_frames"], 3)
        self.assertEqual(result["rekeys"], 2)
        for before, after in [
            ("K 123 124 16000\n", ""), ("K 129 130 16000", "K 129 130 80000"),
            ("L 0 0 12 2", "L 0 0 12 1"), ("K 129 130", "K 122 130"),
            ("R 126 2104000000 500000 0 1000", "R 126 2104000000 500000 0 -1"),
        ]:
            with self.subTest(before=before):
                self.assertIn("rollover", trial(original.replace(before, after))[1])
        for bad in ["K 129 131 21", "K 129 130 -1", "K 130 130 2000", "K 1"]:
            with self.assertRaises(RuntimeError):
                trial(original.replace("K 129 130 16000", bad))
        self.args.rollover = False
        with self.assertRaises(RuntimeError):
            trial(original)

    def test_fragment_width_is_bound_to_the_workload(self):
        validate = summarize.__globals__["validate_frame_path"]
        self.args.mode = "nv12"
        self.args.fragment_bytes = 8932
        validate(self.args, "darwin")
        result, _ = self.measure("R 120 2002000000 1 0\n")
        self.assertEqual(result["fragment_bytes"], 8932)
        for width in [0, 9000, 65536]:
            self.args.fragment_bytes = width
            with self.assertRaises(RuntimeError):
                validate(self.args, "darwin")

    def test_studio_interleaving_requires_a_studio_publisher(self):
        validate = summarize.__globals__["validate_frame_path"]
        self.args.studio_interleaving = True
        validate(self.args, "darwin")
        result, _ = self.measure("R 120 2002000000 1 0\n")
        self.assertTrue(result["studio_interleaving"])
        for mode in ["studio-high", "studio-high225"]:
            self.args.mode = mode
            validate(self.args, "darwin")
            self.assertEqual(summarize.__globals__["WIRE_LIMIT"][mode], 150)
        self.args.mode = "avc"
        with self.assertRaises(RuntimeError):
            validate(self.args, "darwin")

    def test_surface_requires_live_on_macos(self):
        validate = summarize.__globals__["validate_frame_path"]
        self.args.frame_path = "surface"
        with self.assertRaises(RuntimeError):
            validate(self.args, "darwin")
        self.args.mode = "hevc"
        validate(self.args, "darwin")
        with self.assertRaises(RuntimeError):
            validate(self.args, "linux")

    def test_link_allocation_and_different_inputs(self):
        budget = summarize.__globals__["budget"]
        self.fanout_trace()
        self.assertEqual(budget(self.args), (1000, 200))
        self.args.link = "2500"
        self.args.scene = "detail"
        result, _ = self.measure("R 120 2002000000 1 0\n")
        self.assertEqual((result["link_mbps"], result["pacing_mbps"]), (2500, 500))
        self.assertEqual(result["scene"], "detail")
        self.args.mode, self.args.link, self.args.viewers = "i422", "default", 1
        self.assertEqual(budget(self.args), (None, 2500))
        self.args.streams, self.args.link = 4, "10000"
        self.assertEqual(budget(self.args), (10000, 2000))
        self.args.link = "0"
        with self.assertRaises(RuntimeError):
            budget(self.args)

    def test_no_delivery_retains_workload_and_failures(self):
        self.fanout_trace()
        self.args.link = "2500"
        result, failures = self.measure("")
        self.assertEqual(result["failed_gates"], ["no deliveries"])
        self.assertEqual(failures, result["failed_gates"])
        self.assertEqual((result["viewers"], result["pacing_mbps"]), (4, 500))

    def test_late_start_is_separate_from_sdk_latency(self):
        path = self.root / "tx.trace"
        path.write_text(path.read_text().replace(
            "T 121 2016666666 0 300000 500000 0 20 0",
            "T 121 2032666666 16000000 300000 500000 0 20 4000000"))
        self.args.gate = False
        result, failures = self.measure(
            "R 120 2002000000 500000 0\nR 121 2036666666 500000 1\nR 122 2039333333 500000 0\n"
        )
        self.assertEqual(result["start_lag_us"], [0, 16000, 16000])
        self.assertEqual(result["busy_lag_us"], [0, 4000, 4000])
        self.assertEqual(result["wake_lag_us"], [0, 12000, 12000])
        self.assertEqual(result["sdk_us"], [4100, 6100, 6100])
        self.assertEqual(result["scheduled_p99_us"], 20100)
        self.assertEqual(result["failed_gates"], ["deadlines"])
        self.assertEqual(failures, [])

    def test_delivery_duration_includes_slow_receiver_and_backlog(self):
        result, failures = self.measure(
            "R 120 2002000000 1 0\nR 121 2020666666 1 0\nR 122 2099900000 1 0\n"
        )
        self.assertAlmostEqual(result["delivered_fps"], 30)
        self.assertIn("throughput", failures)
        path = self.root / "tx.trace"
        path.write_text(path.read_text().replace("T 120 2000000000 0 ", "T 120 2000000000 50000000 "))
        result, failures = self.measure(
            "R 120 2002000000 1 0\nR 121 2020666666 1 0\nR 122 2099900000 1 0\n"
        )
        self.assertAlmostEqual(result["delivered_fps"], 20)
        self.assertIn("throughput", failures)

    def test_external_transport_excludes_codec_intervals(self):
        self.args.mode = "avc"
        result, _ = self.measure(
            "R 120 2002000000 500000 0 500\nR 121 2020666666 500000 1 500\nR 122 2039333333 500000 0 500\n"
        )
        self.assertEqual(result["between_codecs_us"], [3100, 5100, 5100])

    def test_live_requires_audio_and_uses_profile_ceiling(self):
        self.args.mode="hevc"
        records="R 120 2002000000 1 0 21000\nR 121 2020666666 1 0 10\nR 122 2039333333 1 0 20\n"
        result,failures=self.measure(records)
        self.assertEqual(result["audio_ready_p99_us"],21000)
        self.assertEqual(set(failures),{"audio","bandwidth"})
        result,failures=self.measure(records.replace("21000","-1"))
        self.assertEqual(result["missing_audio"],1)
        self.assertIn("audio",failures)

    def test_compare_rejects_missing_runs(self):
        result, _ = self.measure("R 120 2002000000 1 0\n")
        trials = [dict(result, profile=profile, binary_bytes=size)
                  for profile, size in [("release", 100), ("performance", 110), ("compact", 90)]
                  for _ in range(5)]
        with redirect_stdout(StringIO()) as out:
            compare(trials)
        self.assertIn("-10.00%", out.getvalue())
        self.assertIn("throughput (5/5)", out.getvalue())
        for name, value in [("viewers", 4), ("timer", "spin"), ("scene", "detail"), ("frame_path", "surface"), ("rollover", True), ("connected_udp", True), ("studio_interleaving", True), ("fragment_bytes", 8932),
                            ("link_mbps", 2500), ("impairment", "burst"), ("clock_error_us", 200)]:
            with self.subTest(name=name), self.assertRaises(ValueError):
                compare([dict(trials[0], **{name: value}), *trials[1:]])
        with self.assertRaises(ValueError):
            compare(trials[:-1])

    def test_same_runner_pairs_require_balanced_order_and_equal_settings(self):
        result, _ = self.measure("R 120 2002000000 1 0\n")
        base, candidate = "a" * 40, "b" * 40
        trials = []
        for revision in [base, candidate, candidate, base] * 4:
            old = revision == base
            trials.append(dict(result, revision=revision, profile="performance",
                               binary_bytes=100 if old else 90, path="loopback", clock_error_us=0,
                               sdk_us=[3000, 4000, 5000] if old else [2000, 4000, 6000]))
        with redirect_stdout(StringIO()) as out:
            paired(trials, base, candidate)
        self.assertIn("throughput (8/8)", out.getvalue())
        self.assertIn("SDK p50 ms | 3.000 | 2.000 | -1.000 | 8/8", out.getvalue())
        self.assertIn("SDK p99 ms | 5.000 | 6.000 | +1.000 | 0/8", out.getvalue())
        self.assertIn("SDK p95 ms | 4.000 | 4.000 | +0.000 | 0/8", out.getvalue())
        for name, value in [("revision", candidate), ("binary_bytes", 101), ("frames", 4),
                            ("profile", "compact"), ("scene", "detail"), ("loss", 0.1),
                            ("frame_path", "surface"), ("studio_interleaving", True), ("fragment_bytes", 8932), ("timer", "coarse"), ("sdk_us", None)]:
            with self.subTest(name=name), self.assertRaises(ValueError):
                paired([dict(trials[0], **{name: value}), *trials[1:]], base, candidate)
        with self.assertRaises(ValueError):
            paired(trials[:-1], base, candidate)
        with self.assertRaises(ValueError):
            paired(trials, candidate, candidate)

    def test_absent_and_late_are_both_missed(self):
        result, failures = self.measure("R 120 2020000000 500000 0\nR 122 2039333333 500000 0\n")
        self.assertEqual(result["missed"], 2)
        self.assertEqual(result["received"], 2)
        self.assertEqual(set(failures), {"throughput", "deadlines", "sdk_latency"})

    def test_bad_clock_and_duplicate_are_rejected(self):
        for records in ["R 120 1999000000 1 0\n", "R 120 2000000000 1 0\n" * 2,
                        "R 120 2000000000 -1 0\n", "R 120 2000000000 1 -2\n"]:
            with self.assertRaises(RuntimeError):
                self.measure(records)

    def test_incomplete_or_replaced_resource_summaries_fail(self):
        path = self.root / "tx.trace"
        trace = path.read_text()
        for bad in [trace.split("S ")[0], trace + "S 1 1 1\n", trace + "T 123 0 0 1 1 0 0 0\n"]:
            path.write_text(bad)
            with self.assertRaises(RuntimeError):
                self.measure("R 120 2002000000 500000 0\n")


if __name__ == "__main__":
    unittest.main()
