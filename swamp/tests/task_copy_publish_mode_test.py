"""The publish .env content check and public mode words: a word of a mode key's public words that only exempting lines of the copy's
file and the render hold, read raw, is no value (task 6688's refusal of APP_ENV=development and "development" in a guide). Every value is invented.

The step's own script, through task_copy_publish_test.py's TaskPublishTest helpers; its own whole-file unit, apart from that file, so
each file stays within one unit's bound.
"""
import importlib.util
import os
import re
import shutil
import unittest
import uuid
from unittest import mock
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

    # A guide that uses public mode words in prose; the start tree of copy_repository holds neither word.
    PROSE = {'docs/guide.md': 'Run the relay in development first, then in production.\n'}
    # Task 6688's case: the render writes APP_ENV=development.
    RENDER = 'APP_ENV=development\nAPP_KEY=base64:not-a-real-key-0000\n'

    def guide(self):
        work, start = self.copy_repository()
        commit = self.commit(work, 'guide', self.PROSE)
        return self.candidate(work), start, commit

    def refuses_everywhere(self, cases):
        """Each (copy, render) refuses the guide in a new file and the same words in the pull request body."""
        repository, start, commit = self.guide()
        for name, (copy, rendered) in cases.items():
            with self.subTest(name):
                done = self.content_check(repository, start, copy=copy, rendered=rendered)
                self.refused(done, "a value of the .env is in the file 'docs/guide.md'", commit)
                self.assertNotIn('development', done.stderr)
                pull = {'title': 'Relay guide', 'body': 'Tested in development.'}
                self.refused(self.content_check(repository, start, copy=copy, rendered=rendered, pull_request=pull), 'pull request title or body')

    def test_a_public_mode_word_carried_only_by_exempting_lines_is_no_value(self):
        """The word passes when every line of both references that holds it is exactly a listed key and that key's word."""
        cases = {'bare, in the copy': ('APP_KEY=base64:not-a-real-key-0000\nAPP_ENV=development\n', ''),
                 'in the render': ('APP_NAME=Orbit\n', self.RENDER),
                 'double-quoted': ('APP_ENV="development"\n', self.RENDER),
                 'single-quoted, spaces round "="': ("APP_ENV = 'development'\n", ''),
                 'exported': ('export APP_ENV=development\r\n', ''),
                 'commented': ('# APP_ENV=development\n#export NODE_ENV="production"\n', self.RENDER),
                 'other keys and words': ('NODE_ENV=production\nLOG_LEVEL=critical\nLOG_CHANNEL=errorlog\nAPP_ENV=development\n', '')}
        work, start = self.copy_repository()
        self.commit(work, 'guide', {**self.PROSE, 'docs/logs.md': 'Level critical goes to errorlog.\n'})
        repository = self.candidate(work)
        for name, (copy, rendered) in cases.items():
            with self.subTest(name):
                done = self.content_check(repository, start, copy=copy, rendered=rendered)
                self.assertEqual(done.returncode, 0, done.stderr)
        pull = {'title': 'Document the development relay', 'body': 'Tested in development and production.'}
        self.assertEqual(self.content_check(repository, start, copy='APP_ENV=development\nNODE_ENV=production\n', pull_request=pull).returncode, 0, 'pull')

    def test_a_public_mode_word_in_a_commit_message_or_author_passes_and_a_value_there_refuses(self):
        work, start = self.copy_repository()
        self.git('commit', '--quiet', '--allow-empty', '--author=development relay <relay@example.test>', '-m', 'Run the relay in development', cwd=work)
        self.assertEqual(self.content_check(self.candidate(work), start, copy=self.ENV, rendered=self.RENDER).returncode, 0)
        for name, arguments in {'message': ['-m', 'use pa55-w0rd-xyz'],
                                'author': ['--author=pa55-w0rd-xyz <invented@example.test>', '-m', 'x']}.items():
            with self.subTest(name):
                work, start = self.copy_repository()
                self.git('commit', '--quiet', '--allow-empty', *arguments, cwd=work)
                self.refused(self.content_check(self.candidate(work), start, copy=self.ENV, rendered=self.RENDER), 'message or author of commit')

    def test_a_fragment_of_a_longer_value_is_never_exempt(self):
        """Review finding 1: the word is part of a longer value, with an escaped or a physical newline in it."""
        self.refuses_everywhere({
            'double-quoted escaped newline': ('APP_ENV="development\\nproduction"\n', ''),
            'single-quoted escaped newline': ("APP_ENV='development\\nproduction'\n", ''),
            'unquoted escaped newline': ('APP_ENV=development\\nproduction\n', ''),
            'physical newline in a quoted value': ('APP_ENV="development\nproduction"\n', ''),
            'physical newline in a single-quoted value': ("APP_ENV='development\nproduction'\n", ''),
        })

    def test_a_multi_line_value_keeps_its_longer_fragments_and_only_its_public_word_passes(self):
        """No dotenv parser: an assignment-shaped line of a public word inside a quoted value exempts that word alone. Every other
        fragment of 8 bytes or more that the extraction gives the value stays checked."""
        for copy in ['NOTE="first fragment line\nAPP_ENV=development\nok"\n',
                     '# delimiter " here\nNOTE="first fragment line\nAPP_ENV=development\nok"\n']:
            with self.subTest(copy=copy[:12]):
                work, start = self.copy_repository()
                self.commit(work, 'word', self.PROSE)
                self.assertEqual(self.content_check(self.candidate(work), start, copy=copy).returncode, 0)
                commit = self.commit(work, 'fragment', {'docs/fragment.md': 'the first fragment line\n'})
                done = self.content_check(self.candidate(work), start, copy=copy)
                self.refused(done, "file 'docs/fragment.md'", commit)
                self.assertNotIn('first fragment', done.stderr)

    def test_a_word_that_any_other_line_holds_is_still_a_value(self):
        """Review finding 2 and the first rules: the render's APP_ENV=development with a copy line that holds the word otherwise."""
        cases = {name: (copy, self.RENDER) for name, copy in {
            'another key': 'DB_PASSWORD=development\n',
            'another key in a comment line': '# OLD_SECRET=development\n',
            'a line of its own': 'development\n',
            'a mode key whose words lack it': 'LOG_LEVEL=development\n',
            'an inline comment after the word': 'NOTE=development#local\n',
            'an inline comment on the mode key': 'APP_ENV=development # mode\n',
            'a double-quoted key name': '"APP_ENV"=development\n',
            'a single-quoted key name': "'APP_ENV'=development\n",
            'an exported quoted key name': 'export "APP_ENV"=development\n',
            'a name beginning with a digit': '1APP_ENV=development\n',
            'a name beginning with a dot': '.APP_ENV=development\n',
            'a Unicode letter in the name': 'APP_ÉNV=development\n',
            'a UTF-8 BOM on the first line': '\ufeffAPP_ENV=development\n',
            'CR-only line ends': 'APP_NAME=Orbit\rAPP_ENV=development\r',
            'the word in a longer value': 'DB_URL=pgsql://development.invalid/db\n'}.items()}
        cases['another key only in the render'] = ('APP_ENV=development\n', 'DB_PASSWORD="development"\n')
        self.refuses_everywhere(cases)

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
        """The whole-file match is by blob identity, apart from the values."""
        work, start = self.copy_repository()
        add = self.commit(work, 'backup', {'env.backup': 'APP_ENV=development\n'})
        self.refused(self.content_check(self.candidate(work), start, copy='APP_ENV=development\n'), "the whole .env is the file 'env.backup'", add)


class FailClosedTest(unittest.TestCase):
    """The new pass only ever subtracts verified exempt words: with no exempt word, a NUL byte, or an error of the base's own commands
    the step ends as the base does, and an error of the new pass leaves the base's list whole."""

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

    LABEL = 'LABEL=fixture-note\n'

    def shim(self, tool, condition, action='exit 2'):
        """A `tool` before the real one on PATH that, when its arguments and its standard output's path match the `case` pattern,
        marks the hit and runs `action` instead."""
        folder = self.root / ('shim-' + tool + '-' + uuid.uuid4().hex)
        folder.mkdir()
        self.hits = folder / 'hit'
        real = shutil.which(tool)
        (folder / tool).write_text('#!/bin/sh\ncase "$* $(readlink /proc/$$/fd/1)" in ' + condition + ') : >' + str(self.hits) + '; '
                                   + action + ';; esac\nexec ' + real + ' "$@"\n')
        (folder / tool).chmod(0o755)
        return mock.patch.dict(os.environ, {'PATH': str(folder) + ':' + os.environ['PATH']})

    def unchecked(self, done):
        self.assertNotIn(done.returncode, [0, 3], done.stderr)
        self.assertNotIn('tasks.publish_secret_content', done.stderr)

    def test_a_nul_byte_ends_as_on_the_base(self):
        """Review finding A, three placements. On the base each is unchecked: the NUL value breaks the start-tree read."""
        cases = {'a value with a NUL beside another value': (self.LABEL + 'BINARY=abc\0binary\n', {'docs/note.md': 'fixture-note\n'}),
                 'a NUL before a key': ('\0' + self.LABEL + 'APP_ENV=development\n', {'docs/note.md': 'fixture-note\n'}),
                 'a NUL in the published file': (self.LABEL + 'BINARY=abc\0binary\n', {'docs/note.md': 'fixture-note\0more\n'})}
        for name, (copy, files) in cases.items():
            with self.subTest(name):
                work, start = self.copy_repository()
                self.commit(work, 'x', files)
                self.unchecked(self.content_check(self.candidate(work), start, copy=copy))

    def test_a_failed_sort_of_the_base_list_ends_as_on_the_base(self):
        """Review finding B: the base's own sort fails, and the step fails unchecked, also with a value in the pull request body."""
        work, start = self.copy_repository()
        self.commit(work, 'x', {'app.txt': 'changed\n'})
        repository = self.candidate(work)
        for copy in [self.LABEL, self.LABEL + 'APP_ENV=development\n']:
            with self.subTest(copy=copy), self.shim('sort', '*/content/all\\ *'):
                self.unchecked(self.content_check(repository, start, copy=copy, pull_request={'title': 'Fix', 'body': 'see fixture-note'}))

    # Each command of the step's public_words pass, in order, with the `case` pattern that picks it out; a `[` test needs no shim.
    PASS = [('tr', '*/content/plain-file'), ('cmp', '*/content/plain-file*'), ('tr', '*/content/plain-rendered'),
            ('cmp', '*/content/plain-rendered*'), ('awk', '*mode*APP_ENV*'), ('awk', '*in\\ drop*'), ('grep', '*/content/grepped'),
            ('cmp', '*/content/grepped*'), ('mv', '*/content/kept*')]

    def test_the_list_names_every_command_of_the_pass(self):
        run = self.cel('Check the .env content', 'run', self.copy, {})
        body = run[run.index('public_words() {\n') + len('public_words() {\n'):run.index('\n}\npublic_words || :')]
        commands = [line.split()[0].lstrip('{') or line.split()[1] for line in body.split('\n') if re.match(r'  [^ ]', line)]
        self.assertEqual([command for command in commands if command != '['], [tool for tool, _ in self.PASS])

    def test_a_failure_of_any_command_of_the_pass_leaves_the_base_list_whole(self):
        """Each command fails in turn: "development" stays a checked value and its publish refuses, in a file and in the PR body."""
        copy = self.LABEL + 'APP_ENV=development\n'
        work, start = self.copy_repository()
        self.commit(work, 'x', {'docs/guide.md': 'In development.\n'})
        word = self.candidate(work)
        pull = {'title': 'Fix', 'body': 'In development.'}
        self.assertEqual(self.content_check(word, start, copy=copy).returncode, 0)
        for index, (tool, condition) in enumerate(self.PASS):
            with self.subTest(index=index, tool=tool), self.shim(tool, condition):
                self.refused(self.content_check(word, start, copy=copy), "file 'docs/guide.md'")
                self.assertTrue(self.hits.exists(), 'the shim never ran')
                self.refused(self.content_check(word, start, copy=copy, pull_request=pull), 'pull request title or body')

    def test_a_failed_nul_test_never_enables_the_exemption(self):
        """Review 4344 finding 1: a reference with a NUL byte, and a NUL test that fails or writes nothing, refuse "development"."""
        copy = 'APP_ENV=development\nX=a\0b\n'
        work, start = self.copy_repository()
        self.commit(work, 'x', {'app.txt': 'changed\n'})
        repository = self.candidate(work)
        pull = {'title': 'Fix', 'body': 'In development.'}
        self.refused(self.content_check(repository, start, copy=copy, pull_request=pull), 'pull request title or body')
        for tool, condition, action in [('tr', '*/content/plain-file', 'exit 2'), ('tr', '*/content/plain-file', 'exit 0'),
                                        ('tr', '*/content/plain-file', 'cat; exit 2'), ('cmp', '*/content/plain-file*', 'exit 2')]:
            for source in [copy, 'APP_ENV=development\n']:
                with self.subTest(tool=tool, action=action, nul='\0' in source), self.shim(tool, condition, action):
                    self.refused(self.content_check(repository, start, copy=source, pull_request=pull), 'pull request title or body')
                    self.assertTrue(self.hits.exists())

    def test_a_wrong_subtraction_result_ends_as_on_the_base(self):
        """Review 4344 finding 2: a subtraction that repeats a row, or puts a 65,536-byte value in place of the one it omits."""
        copy = 'APP_ENV=development\nNOTE=another-note\n' + self.LABEL
        work, start = self.copy_repository()
        self.commit(work, 'x', {'app.txt': 'changed\n'})
        repository = self.candidate(work)
        pull = {'title': 'Fix', 'body': 'see fixture-note'}
        self.refused(self.content_check(repository, start, copy=copy, pull_request=pull), 'pull request title or body')
        self.assertEqual(self.content_check(repository, start, copy=copy, pull_request={'title': 'Fix', 'body': 'In development.'}).returncode, 0)
        lie = self.root / 'lie'
        big = 'b' * 65536
        for name, rows in {'a repeated row': ['another-note', 'another-note'], 'an oversized row': ['another-note', big]}.items():
            lie.write_text(''.join(row + '\n' for row in rows))
            for tool, condition in [('grep', '*/content/grepped'), ('awk', '*in\\ drop*')]:
                for status in [0, 1]:
                    with self.subTest(name, tool=tool, status=status), self.shim(tool, condition, 'cat ' + str(lie) + '; exit ' + str(status)):
                        done = self.content_check(repository, start, copy=copy, pull_request=pull)
                        self.refused(done, 'pull request title or body')
                        self.assertTrue(self.hits.exists())

    def test_a_long_value_in_the_list_changes_no_outcome(self):
        """A 65,536-byte value of the .env: the step ends as on the base, with and without a public word to exempt."""
        big = 'v' * 65536
        work, start = self.copy_repository()
        self.commit(work, 'x', {'app.txt': 'changed\n'})
        repository = self.candidate(work)
        for copy in ['BIG=' + big + '\n' + self.LABEL, 'BIG=' + big + '\nAPP_ENV=development\n' + self.LABEL]:
            with self.subTest(exempt='APP_ENV' in copy):
                self.unchecked(self.content_check(repository, start, copy=copy, pull_request={'title': 'Fix', 'body': 'see fixture-note'}))

del Helpers

if __name__ == '__main__':
    unittest.main()
