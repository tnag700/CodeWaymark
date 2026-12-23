"""The fixed R07 harness accepts only matching local debug and test receipts."""
from io import BytesIO
import unittest

import verify_r07_34 as r07


class Receipts(unittest.TestCase):
    def test_receipt_binds_pid_module_dll_pdb_and_document(self):
        parts = ["pass", "42", "e066246b-c559-45ca-8271-d8e828836990", "a" * 64, "b" * 64, "c" * 64]
        expected = (42, *parts[2:])
        r07.verify_receipt(" ".join(parts) + "\r\n", *expected)
        for pos, original in enumerate(parts):
            with self.subTest(field=pos), self.assertRaises(RuntimeError):
                r07.verify_receipt(" ".join(parts[:pos] + [original + "1"] + parts[pos+1:]), *expected)
        with self.assertRaises(RuntimeError):
            r07.verify_receipt("extra\n" + " ".join(parts), *expected)

    def test_trx_requires_one_pass_for_pinned_test(self):
        row = f'<UnitTestResult testName="{r07.TEST}" outcome="Passed"/>'
        for item in (row, row * 2, row.replace("Passed", "Failed"), row.replace("R07_", "R08_"), ""):
            trx = BytesIO(f'<TestRun xmlns="urn:trx"><Results>{item}</Results></TestRun>'.encode())
            if item == row:
                self.assertEqual(r07.test_outcome(trx), "Passed")
            else:
                with self.assertRaises(RuntimeError):
                    r07.test_outcome(trx)

    def test_matched_frame_is_not_proof_of_a_return(self):
        row = dict(kind="dap_frame", file=r07.SUPERVISOR, line=2810,
                   data=dict(scope="abc", stop=1, frame=0, synthetic=False, breakpoint="verified"))
        report = dict(rows=[row], incomplete=False, next_cursor=None)
        r07.verify_frames(report, [2810], r07.SUPERVISOR)
        for bad in (dict(report, incomplete=True), dict(report, rows=[]),
                    dict(report, rows=[dict(row, kind="observed_outcome")]),
                    dict(report, rows=[dict(row, file="Elsewhere.cs")]),
                    dict(report, rows=[dict(row, line=2809)]),
                    dict(report, rows=[dict(row, data=dict(row["data"], scope=""))]),
                    dict(report, rows=[dict(row, data=dict(row["data"], synthetic=True))])):
            with self.subTest(report=bad), self.assertRaises(RuntimeError):
                r07.verify_frames(bad, [2810], r07.SUPERVISOR)

    def test_build_rejection_is_distinct_from_no_return_site(self):
        gap = dict(kind="observation_gap", label="другая сборка", data=dict(build=None))
        page = dict(rows=[gap], incomplete=True)
        r07.verify_gap(page, None)
        with self.assertRaises(RuntimeError):
            r07.verify_gap(page, "a" * 64)
        for bad in (dict(page, incomplete=False), dict(page, rows=[]),
                    dict(page, rows=[gap, dict(kind="observed_outcome")]),
                    dict(page, rows=[dict(gap, label="Нет возврата")])):
            with self.subTest(report=bad), self.assertRaises(RuntimeError):
                r07.verify_gap(bad, None)


if __name__ == "__main__":
    unittest.main()
