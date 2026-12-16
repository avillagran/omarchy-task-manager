import json
import pathlib
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
LOCALES = ('en', 'es', 'pt', 'fr', 'de')


class ChangelogAndI18nTest(unittest.TestCase):
    def test_i18n_has_matching_keys_across_all_locales(self):
        data = json.loads((ROOT / 'i18n.json').read_text(encoding='utf-8'))
        self.assertEqual(set(data.keys()), set(LOCALES))
        base = set(data['en'].keys())
        for key in ('prefsTabChangelog', 'changelogCurrent', 'changelogEmpty', 'changelogAuthor'):
            self.assertIn(key, base)
        for loc in LOCALES[1:]:
            self.assertEqual(set(data[loc].keys()), base, f'key mismatch in {loc}')

    def test_changelog_matches_manifest_and_has_all_locales(self):
        manifest = json.loads((ROOT / 'manifest.json').read_text(encoding='utf-8'))
        entries = json.loads((ROOT / 'changelog.json').read_text(encoding='utf-8'))
        self.assertIsInstance(entries, list)
        self.assertGreater(len(entries), 0)
        self.assertEqual(entries[0]['version'], manifest['version'])
        seen = set()
        for entry in entries:
            ver = entry['version']
            self.assertNotIn(ver, seen)
            seen.add(ver)
            self.assertRegex(entry['date'], r'^\d{4}-\d{2}-\d{2}$')
            for loc in LOCALES:
                self.assertIsInstance(entry['title'].get(loc), str)
                self.assertTrue(entry['title'][loc].strip(), f'empty title for {ver}/{loc}')
                items = entry['items'].get(loc)
                self.assertIsInstance(items, list)
                self.assertGreater(len(items), 0, f'empty items for {ver}/{loc}')
                for item in items:
                    self.assertIsInstance(item, str)
                    self.assertTrue(item.strip())


if __name__ == '__main__':
    unittest.main()
