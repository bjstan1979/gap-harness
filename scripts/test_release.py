"""Offline regression tests for the release preparation workflow."""
import unittest

from release import bump, validate


class ReleaseTests(unittest.TestCase):
    manifest = '[package]\nname = "gap-harness"\nversion = "2.9.9"\n'
    lock = '[[package]]\nname = "gap-harness"\nversion = "2.9.9"\n'
    log = """# Changelog

## [Unreleased]

### Fixed

- New fix.

## [2.9.9] - 2026-12-01

- Earlier change.

[Unreleased]: https://github.com/bjstan1979/gap-harness/compare/v2.9.9...HEAD
"""

    def test_bump_updates_all_files_and_extracts_only_new_notes(self):
        for level, version in [('patch', '2.9.10'), ('minor', '2.10.0'), ('major', '3.0.0')]:
            with self.subTest(level=level):
                files = bump(self.manifest, self.lock, self.log, level)
                self.assertEqual(validate(*files, f'v{version}'), (version, '', '### Fixed\n\n- New fix.'))
                self.assertIn(f'v2.9.9...v{version}', files[2])
                with self.assertRaises(SystemExit):
                    bump(*files, 'patch')

    def test_tag_must_match_and_have_no_pending_changes(self):
        validate(self.manifest, self.lock, self.log)
        with self.assertRaises(SystemExit):
            validate(self.manifest, self.lock, self.log, 'v2.9.9')
        files = bump(self.manifest, self.lock, self.log, 'patch')
        with self.assertRaises(SystemExit):
            validate(*files, 'v2.9.9')

    def test_reject_stale_lock_or_changelog(self):
        manifest, lock, _ = bump(self.manifest, self.lock, self.log, 'patch')
        with self.assertRaises(SystemExit):
            validate(manifest, lock, self.log)
        with self.assertRaises(SystemExit):
            validate(manifest, self.lock, self.log)


if __name__ == '__main__':
    unittest.main()
