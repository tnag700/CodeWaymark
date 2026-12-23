import pickle
import subprocess
import sys
import unittest
from types import SimpleNamespace
from unittest.mock import MagicMock, patch

if __package__:
    from . import postgres35
else:
    import postgres35


IMAGE = "sha256:" + "a" * 64
CONTAINER = "b" * 64
RESTART_REPLIES = [IMAGE, CONTAINER, "127.0.0.1:2345", CONTAINER, "127.0.0.1:3456", CONTAINER, ""]
START_REPLIES = [IMAGE, CONTAINER, "127.0.0.1:2345", CONTAINER, ""]


def fake_driver():
    driver = SimpleNamespace(connect=MagicMock(), OperationalError=ConnectionError)
    probe = driver.connect.return_value.__enter__.return_value.execute
    probe.return_value.fetchone.return_value = (1,)
    return driver


class PostgresTests(unittest.TestCase):
    def test_only_the_full_id_of_local_postgres_18_can_run(self):
        for bad in ("postgres:18", IMAGE[:-1], IMAGE.upper(), IMAGE + "0"):
            with self.subTest(image=bad), self.assertRaises(ValueError):
                postgres35.Postgres(bad)
        with patch.object(postgres35, "_docker", return_value="sha256:" + "c" * 64) as docker:
            with self.assertRaisesRegex(ValueError, "postgres:18"), postgres35.Postgres(IMAGE):
                self.fail("unexpected launch")
            docker.assert_called_once_with("image", "inspect", "--format", "{{.Id}}", "postgres:18")

    def test_rejects_non_loopback_multiple_or_invalid_ports_and_removes_volume(self):
        for address in ("0.0.0.0:5432", "127.0.0.1:12\n[::]:12", "127.0.0.1:0", "127.0.0.1:65536"):
            with self.subTest(address=address), patch.object(
                postgres35, "_docker", side_effect=[IMAGE, CONTAINER, address, CONTAINER, ""]
            ) as docker:
                with self.assertRaisesRegex(RuntimeError, "loopback"), postgres35.Postgres(IMAGE):
                    self.fail("unexpected connection")
                docker.assert_called_with("rm", "--force", "--volumes", CONTAINER)

    def test_interrupted_launch_finds_only_its_own_container(self):
        with patch.object(postgres35, "_docker", side_effect=[
            IMAGE, subprocess.TimeoutExpired("docker", 20), CONTAINER, ""
        ]) as docker:
            with self.assertRaises(subprocess.TimeoutExpired), postgres35.Postgres(IMAGE):
                self.fail("unexpected launch")
            launch, lookup = (call.args for call in docker.call_args_list[1:3])
            self.assertIn("label=" + launch[launch.index("--label") + 1], lookup)
            docker.assert_called_with("rm", "--force", "--volumes", CONTAINER)

    def test_cleanup_refuses_an_unexpected_container_id(self):
        with patch.object(postgres35, "_docker", side_effect=[
            IMAGE, CONTAINER, "0.0.0.0:5432", "c" * 64
        ]) as docker:
            with self.assertRaisesRegex(RuntimeError, "ownership"), postgres35.Postgres(IMAGE):
                self.fail("unexpected launch")
            self.assertNotIn("rm", [call.args[0] for call in docker.call_args_list])

    def test_late_sql_reply_does_not_confirm_recovery(self):
        with patch.dict(sys.modules, psycopg=fake_driver()), patch.object(
            postgres35, "_docker", side_effect=RESTART_REPLIES
        ), postgres35.Postgres(IMAGE) as pg:
            with patch.object(postgres35.time, "monotonic", side_effect=[0, 5, 31]):
                with self.assertRaises(TimeoutError):
                    pg.restart()
            with self.assertRaises(RuntimeError):
                pg.connect()

    def test_statement_limit_is_capped_and_deducts_connection_time(self):
        driver = fake_driver()
        with patch.dict(sys.modules, psycopg=driver), patch.object(
            postgres35, "_docker", side_effect=START_REPLIES
        ), postgres35.Postgres(IMAGE) as pg:
            self.assertEqual(driver.connect.call_args.kwargs["options"], "-c statement_timeout=1500")
            with patch.object(postgres35.time, "monotonic", return_value=10):
                for deadline, ms in ((None, 15000), (130, 15000), (10.25, 250)):
                    pg.connect(deadline=deadline)
                    options = driver.connect.call_args.kwargs
                    self.assertEqual(options["connect_timeout"], 2)
                    self.assertEqual(options["options"], f"-c statement_timeout={ms}")
            with patch.object(postgres35.time, "monotonic", side_effect=[10, 10.25, 10.26]):
                conn = pg.connect(deadline=10.5)
                conn.execute.assert_called_once_with("SET statement_timeout = 250")

    def test_expired_deadline_never_disables_timeout_or_returns_a_late_connection(self):
        driver = fake_driver()
        with patch.dict(sys.modules, psycopg=driver), patch.object(
            postgres35, "_docker", side_effect=START_REPLIES
        ), postgres35.Postgres(IMAGE) as pg:
            driver.connect.reset_mock()
            with patch.object(postgres35.time, "monotonic", return_value=10):
                for deadline in (9, 10, 10.0001):
                    with self.assertRaisesRegex(TimeoutError, "indeterminate"):
                        pg.connect(deadline=deadline)
                driver.connect.assert_not_called()
            for times in ([10, 10.5], [10, 10.25, 10.5]):
                with patch.object(postgres35.time, "monotonic", side_effect=times):
                    with self.assertRaisesRegex(TimeoutError, "indeterminate"):
                        pg.connect(deadline=10.5)
            self.assertEqual(driver.connect.return_value.close.call_count, 2)

    def test_restart_rechecks_sql_and_refreshes_the_port_for_spawned_workers(self):
        driver = fake_driver()
        connection = driver.connect.return_value
        probe = connection.__enter__.return_value.execute
        with patch.dict(sys.modules, psycopg=driver), patch.object(
            postgres35, "_docker", side_effect=RESTART_REPLIES
        ) as docker:
            with postgres35.Postgres(IMAGE) as pg:
                launch = docker.call_args_list[1]
                self.assertIn("--rm", launch.args)
                self.assertIn("--pull=never", launch.args)
                self.assertIn("127.0.0.1::5432", launch.args)
                password = launch.kwargs["env"]["POSTGRES_PASSWORD"]
                self.assertTrue(password and password not in " ".join(launch.args))
                self.assertEqual(driver.connect.call_args.kwargs["port"], 2345)
                pg.restart()
                self.assertEqual(docker.call_args_list[3].args[0], "restart")
                self.assertEqual(probe.call_count, 2)
                worker = pickle.loads(pickle.dumps(pg))
                self.assertIs(worker.connect("subscriber"), connection)
                options = driver.connect.call_args.kwargs
                self.assertEqual(options["host"], "127.0.0.1")
                self.assertEqual(options["port"], 3456)
                self.assertEqual(options["dbname"], "subscriber")
                self.assertEqual(options["options"], "-c statement_timeout=15000")
                self.assertTrue(options["autocommit"] and options["password"] == password)
            with self.assertRaises(RuntimeError):
                pg.connect()
