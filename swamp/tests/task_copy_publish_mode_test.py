"""The publish .env content check and public mode words: a word of a mode key's public words, which every line that carries it
assigns to that key, is no value (task 6688's refusal of APP_ENV=development and "development" in a guide). Every value is invented.

The step's own script, through task_copy_publish_test.py's TaskPublishTest helpers; its own whole-file unit, apart from that file, so
each file stays within one unit's bound.
"""
import importlib.util
import unittest
from pathlib import Path

# The runner starts this file as `python3 -I`, which keeps its folder off the import path: load the helpers by their path.
_spec = importlib.util.spec_from_file_location('task_copy_publish_test', Path(__file__).parent / 'task_copy_publish_test.py')
publish = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(publish)
# Its helpers only: a TestCase bound in this module would run its cases here too.
Helpers = publish.TaskPublishTest


class PublicModeWordTest(unittest.TestCase):
    """The step "Check the .env content" of the publish workflow, on made-up repositories."""

    ENV = Helpers.ENV
    git = Helpers.git
    setUp = Helpers.setUp
    cel = Helpers.cel
    commit = Helpers.commit
    candidate = Helpers.candidate
    scanned = Helpers.scanned
    content_check = Helpers.content_check
    copy_repository = Helpers.copy_repository
    refused = Helpers.refused

    # A guide that uses a public mode word in prose; the start tree of copy_repository does not hold the word.
    PROSE = {'docs/guide.md': 'Run the relay in development first, then in production.\n'}

    def test_a_public_mode_word_carried_only_by_mode_keys_is_no_value(self):
        """Task 6688's refusal: APP_ENV=development in the .env and "development" in a new guide. Every line that carries the word,
        in the copy's file and in the render, assigns it to a public mode key, also in a comment line, so the publish passes."""
        cases = {'copy file': ('APP_KEY=base64:not-a-real-key-0000\nAPP_ENV=development\n', ''),
                 'render': ('APP_NAME=Orbit\n', 'APP_ENV=development\nAPP_KEY=base64:not-a-real-key-0000\n'),
                 'quoted, exported, with an inline comment': ('export APP_ENV="development" # mode\nNODE_ENV=\'production\'\n', ''),
                 'comment line': ('# APP_ENV=development\n#NODE_ENV=production\nLOG_LEVEL=critical\nLOG_CHANNEL=errorlog\n', 'APP_ENV=development\n')}
        work, start = self.copy_repository()
        self.commit(work, 'guide', {**self.PROSE, 'docs/logs.md': 'Level critical goes to errorlog.\n'})
        repository = self.candidate(work)
        for name, (copy, rendered) in cases.items():
            with self.subTest(name):
                done = self.content_check(repository, start, copy=copy, rendered=rendered)
                self.assertEqual(done.returncode, 0, done.stderr)
        # The same words in the pull request title and body pass too.
        pull = {'title': 'Document the development relay', 'body': 'Tested in development and production.'}
        self.assertEqual(self.content_check(repository, start, copy=cases['copy file'][0], pull_request=pull).returncode, 0)

    def test_a_public_mode_word_that_another_line_also_carries_is_still_a_value(self):
        """The word stays a checked value when any line of either reference carries it otherwise: under another key, also in a
        comment line, on a line of its own, or under a key of the list whose public words do not hold it."""
        cases = {'another key': ('APP_ENV=development\nDB_PASSWORD=development\n', ''),
                 'another key in the render only': ('APP_ENV=development\n', 'DB_PASSWORD="development"\n'),
                 'another key in a comment line': ('APP_ENV=development\n# OLD_SECRET=development\n', ''),
                 'a line of its own': ('APP_ENV=development\ndevelopment\n', ''),
                 'a mode key with a word of another key': ('APP_ENV=development\nLOG_LEVEL=development\n', '')}
        for name, (copy, rendered) in cases.items():
            with self.subTest(name):
                work, start = self.copy_repository()
                commit = self.commit(work, 'guide', self.PROSE)
                repository = self.candidate(work)
                done = self.content_check(repository, start, copy=copy, rendered=rendered)
                self.refused(done, "a value of the .env is in the file 'docs/guide.md'", commit)
                self.assertNotIn('development', done.stderr)
        # The pull request text is refused the same way.
        work, start = self.copy_repository()
        self.commit(work, 'x', {'app.txt': 'changed\n'})
        self.refused(self.content_check(self.candidate(work), start, copy=cases['another key'][0],
                                        pull_request={'title': 'Fix', 'body': 'Tested in development.'}), 'pull request title or body')

    def test_a_mode_key_holds_no_exempt_value_outside_its_public_words(self):
        """A token placed under a mode key is a checked value like any other: only the key's public words are exempt."""
        token = 'tk-0f9e8d7c6b5a4f3e2d1c0b9a8f7e6d5c4b3a2f1e'
        # A word that differs from a public word only in case is no public word either.
        for value in [token, 'Development']:
            work, start = self.copy_repository()
            self.commit(work, 'x', {'docs/leak.md': 'see ' + value + '\n'})
            repository = self.candidate(work)
            for key in ['APP_ENV', 'NODE_ENV', 'LOG_LEVEL', 'LOG_CHANNEL']:
                with self.subTest(key=key, value=value[:3]):
                    done = self.content_check(repository, start, copy=key + '=' + value + '\n')
                    self.refused(done, "file 'docs/leak.md'")
                    self.assertNotIn(value, done.stderr)
        work, start = self.copy_repository()
        self.commit(work, 'x', {'app.txt': 'changed\n'})
        self.refused(self.content_check(self.candidate(work), start, copy='APP_ENV=' + token + '\n',
                                        pull_request={'title': 'Fix', 'body': 'Uses ' + token}), 'pull request title or body')

    def test_the_whole_file_of_mode_keys_alone_is_still_refused(self):
        work, start = self.copy_repository()
        add = self.commit(work, 'backup', {'env.backup': 'APP_ENV=development\n'})
        self.refused(self.content_check(self.candidate(work), start, copy='APP_ENV=development\n'), "the whole .env is the file 'env.backup'", add)


del Helpers

if __name__ == '__main__':
    unittest.main()
