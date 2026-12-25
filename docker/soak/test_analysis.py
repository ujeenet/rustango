"""`python3 docker/soak/test_analysis.py`: each verdict can fail."""

import unittest

import analysis as a

STEP = {"id": "pause-pg", "kind": "outage", "instances": ["saas-pg"], "start": 100, "end": 115}


def err(status, start, instance="saas-pg"):
    return (instance, "orders", status, start, start + 1)


class Outages(unittest.TestCase):
    def test_a_step_explains_its_instances_and_time_only(self):
        rows = [err("503", 101), err("503", 200), err("503", 101, "saas-my"), err("503", 125)]
        outside, inside = a.split_errors(rows, [STEP])
        self.assertEqual(outside, [rows[1], rows[2]])
        self.assertEqual(inside["pause-pg"], [rows[0], rows[3]])

    def test_a_request_that_began_before_the_step_is_its_error(self):
        slow = ("saas-pg", "orders", "504", 90, 120)
        self.assertEqual(a.split_errors([slow], [STEP])[0], [])

    def test_a_500_is_never_excused(self):
        for kind in ("outage", "gone", "rolling", "none"):
            self.assertTrue(a.bad_in_step({**STEP, "kind": kind}, [err("500", 101)]), kind)

    def test_only_an_outage_excuses_a_503(self):
        self.assertFalse(a.bad_in_step(STEP, [err("503", 101)]))
        self.assertTrue(a.bad_in_step({**STEP, "kind": "rolling"}, [err("503", 101)]))

    def test_only_a_lone_process_may_refuse_connections(self):
        self.assertTrue(a.bad_in_step(STEP, [err("connect", 101)]))
        self.assertFalse(a.bad_in_step({**STEP, "kind": "gone"}, [err("connect", 101)]))

    def test_recovery_needs_an_answer_after_the_end(self):
        self.assertEqual(a.recovery_secs(STEP, {"saas-pg": [99, 118]}), {"saas-pg": 3})
        self.assertEqual(a.recovery_secs(STEP, {"saas-pg": [99]}), {"saas-pg": None})


class Growth(unittest.TestCase):
    def rise(self, f, n=60):
        return [(i * 10, f(i)) for i in range(n)]

    def test_a_steady_climb_is_growth(self):
        self.assertTrue(a.grows(self.rise(lambda i: 100 + 5 * i), 60, 0.2, 20))

    def test_a_plateau_a_sawtooth_and_a_warm_up_are_not(self):
        for f in (lambda i: 100, lambda i: 100 + 40 * (i % 7), lambda i: min(100 + 30 * i, 220)):
            self.assertFalse(a.grows(self.rise(f), 60, 0.2, 20))

    def test_too_few_samples_decide_nothing(self):
        self.assertIsNone(a.grows(self.rise(lambda i: i, 8), 0, 0.2, 20))

    def test_a_restart_begins_a_new_life(self):
        self.assertEqual(a.lives([(0, 1, "a"), (1, 2, "a"), (2, 1, "b")]),
                         [[(0, 1), (1, 2)], [(2, 1)]])


class Slots(unittest.TestCase):
    def slots(self, *due):
        return [{"due": d, "started": True} for d in due]

    def test_a_slot_started_twice(self):
        twice, _, _ = a.slot_problems(self.slots(0, 60, 60, 120), 60, 0, 999, [])
        self.assertEqual(twice, [60])

    def test_a_missed_slot_unless_a_step_explains_it(self):
        s = self.slots(0, 60, 180)
        self.assertEqual(a.slot_problems(s, 60, 0, 999, [])[1], [120])
        self.assertEqual(a.slot_problems(s, 60, 0, 999, [(100, 130)])[1], [])


class Percentiles(unittest.TestCase):
    def test_nearest_rank(self):
        self.assertEqual(a.percentiles(range(1, 101)), {"n": 100, "p50": 50, "p95": 95, "p99": 99})
        self.assertEqual(a.percentiles([]), {"n": 0})


if __name__ == "__main__":
    unittest.main()
