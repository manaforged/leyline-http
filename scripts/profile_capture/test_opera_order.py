from __future__ import annotations

import pathlib
import tempfile
import unittest
from unittest import mock

from scripts.profile_capture import cli, opera


class OperaChromeOrderTests(unittest.TestCase):
    def test_combined_linux_all_lands_chrome_before_opera(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            profiles = pathlib.Path(tmp)
            chrome_dir = profiles / "chrome"
            chrome_dir.mkdir(parents=True)
            brands = profiles / "brands.toml"
            brands.write_text('[Opera.versions]\n"158" = ["141.0.0.0"]\n')
            events: list[str] = []

            def fake_land_all(items, _date):
                events.append("land_all")
                for family, major, _builds in items:
                    if family == "chrome":
                        (chrome_dir / f"{major}.toml").write_text("[meta]\n")
                return cli.NEEDS_REVIEW

            def fake_dump_chrome(*_args, **_kwargs):
                events.append("dump_opera")
                return {
                    "user_agent": (
                        "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 "
                        "(KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36 OPR/142.0.0.0"
                    )
                }

            with (
                mock.patch.object(cli.plat, "system", return_value="Linux"),
                mock.patch.object(cli, "catalog", return_value=[]),
                mock.patch.object(cli, "print_catalog"),
                mock.patch.object(cli, "fill_chromium", side_effect=lambda f, *_: [("chrome", 159, "chrome-159.0.8154.58")] if f == "chrome" else []),
                mock.patch.object(cli, "fill_firefox", return_value=[]),
                mock.patch.object(cli, "fill_edge", return_value=[]),
                mock.patch.object(cli, "land_all", side_effect=fake_land_all),
                mock.patch.object(opera, "ROOT", profiles),
                mock.patch.object(opera, "PROFILES", profiles),
                mock.patch.object(opera, "BRANDS", brands),
                mock.patch.object(opera, "live_opera_version", return_value="142.0.6098.32"),
                mock.patch.object(opera, "opera_linux", return_value=profiles / "opera"),
                mock.patch.object(opera, "dump_chrome", side_effect=fake_dump_chrome),
                mock.patch.object(opera, "document_brand", return_value=[]),
            ):
                rc = cli.main(["all"])

            self.assertEqual(rc, cli.NEEDS_REVIEW)
            self.assertEqual(events, ["land_all", "dump_opera"])
            self.assertIn('"159" = ["142.0.0.0"]', brands.read_text())

    def test_standalone_opera_errors_when_base_chrome_profile_missing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            profiles = pathlib.Path(tmp)
            (profiles / "chrome").mkdir(parents=True)
            brands = profiles / "brands.toml"
            brands.write_text('[Opera.versions]\n"158" = ["141.0.0.0"]\n')

            with (
                mock.patch.object(cli.plat, "system", return_value="Linux"),
                mock.patch.object(cli, "catalog", return_value=[]),
                mock.patch.object(cli, "print_catalog"),
                mock.patch.object(opera, "ROOT", profiles),
                mock.patch.object(opera, "PROFILES", profiles),
                mock.patch.object(opera, "BRANDS", brands),
                mock.patch.object(opera, "live_opera_version", return_value="142.0.6098.32"),
                mock.patch.object(opera, "opera_linux", return_value=profiles / "opera"),
                mock.patch.object(
                    opera,
                    "dump_chrome",
                    return_value={
                        "user_agent": (
                            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 "
                            "(KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36 OPR/142.0.0.0"
                        )
                    },
                ),
            ):
                with self.assertRaises(SystemExit) as ctx:
                    cli.main(["opera"])

            self.assertIn("needs Chrome 159 profile", str(ctx.exception))


if __name__ == "__main__":
    unittest.main()
