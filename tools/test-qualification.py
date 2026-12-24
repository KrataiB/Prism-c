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


compare = runpy.run_path(str(Path(__file__).with_name("compare-endpoints.py")))["compare"]


class Measurements(unittest.TestCase):
    def setUp(self):
        private = TemporaryDirectory()
        self.addCleanup(private.cleanup)
        self.root = Path(private.name)
        self.args = SimpleNamespace(
            binary=Path(__file__), frames=3, streams=1, loss=0, skew_us=100,
            mode="studio", viewers=1, profile="performance", role="rx", gate=True,
        )
        with (self.root / "tx.trace").open("w") as output:
            for index in range(123):
                at = index * 1_000_000_000 // 60
                print("T", index, at, 0, 300000, 500000, 0, 20, 0, file=output)
            print("S 20000 20000000 20000000", file=output)

    def measure(self, records):
        if self.args.mode=="studio":
            records="".join(line+" 1000\n" for line in records.splitlines())
        (self.root / "rx.trace").write_text(
            records + "L 0 0 2 0\nS 10000 20000000 20000000\n"
        )
        with redirect_stdout(StringIO()) as out:
            failures = summarize(self.root, self.args)
        return json.loads(out.getvalue()), failures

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
        with self.assertRaises(ValueError):
            compare(trials[:-1])

    def test_absent_and_late_are_both_missed(self):
        result, failures = self.measure("R 120 2020000000 500000 0\nR 122 2039333333 500000 0\n")
        self.assertEqual(result["missed"], 2)
        self.assertEqual(result["received"], 2)
        self.assertEqual(set(failures), {"throughput", "deadlines", "sdk_latency"})

    def test_bad_clock_and_duplicate_are_rejected(self):
        for records in ["R 120 1999000000 1 0\n", "R 120 2000000000 1 0\n" * 2]:
            with self.assertRaises(RuntimeError):
                self.measure(records)


if __name__ == "__main__":
    unittest.main()
