"""The default's clone files and its seed's manifest (swamp/ansible/instance_seed_files.py): each item lands as the executor's
instance.prepare places it, and the manifest records what a clone's prepare compares, so a seed whose files a clone renders the same
way is skipped item by item."""
import contextlib
import hashlib
import io
import json
import importlib.util
import os
import sys
import tempfile
import unittest
from unittest import mock
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location('instance_seed_files', ROOT / 'swamp/ansible/instance_seed_files.py')
seed = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(seed)

UID, GID = os.getuid(), os.getgid()
# The test runs as its own user, so the root-owned folder is the user's here.
seed.FOLDER_OWNER = (UID, GID)


def digest(text):
    return hashlib.sha256(text.encode()).hexdigest()


class SeedFilesTest(unittest.TestCase):
    def setUp(self):
        self.root = tempfile.mkdtemp()

    def path(self, name):
        return os.path.join(self.root, name)

    def test_each_item_lands_as_prepare_places_it_and_the_manifest_records_its_state(self):
        items = [
            {'file': {'path': self.path('etc/gitconfig'), 'uid': UID, 'gid': GID, 'mode': '0644', 'content': '[safe]\n', 'parents': True}},
            {'folder': {'path': self.path('agent'), 'files': [{'path': 'AGENTS.md', 'content': '# Note\n'},
                                                              {'path': '.skills/one/SKILL.md', 'content': 'skill\n'}]}},
            {'link': {'path': self.path('home/.claude/CLAUDE.md'), 'target': self.path('agent/AGENTS.md'), 'owner': {'uid': UID, 'gid': GID}}},
        ]
        os.makedirs(self.path('agent'))
        Path(self.path('agent/removed.md')).write_text('gone\n')

        for item in items:
            seed.place(item, '')
        manifest = seed.record(items, '')

        self.assertEqual(Path(self.path('etc/gitconfig')).read_text(), '[safe]\n')
        self.assertEqual(manifest['files'][self.path('etc/gitconfig')], {'sha256': digest('[safe]\n'), 'uid': UID, 'gid': GID, 'mode': '0644'})
        # The folder is made again with exactly its files: a file the Project removed is gone.
        self.assertEqual(manifest['folders'][self.path('agent')],
                         {'files': {'AGENTS.md': digest('# Note\n'), '.skills/one/SKILL.md': digest('skill\n')}, 'skills': True})
        self.assertEqual(manifest['links'], {self.path('home/.claude/CLAUDE.md'): self.path('agent/AGENTS.md')})

    def test_the_manifest_records_the_mail_sockets_wants_links(self):
        # The manifest records the mail wants links that mail setup left in the default, read from disk; none is placed from a unit list.
        wants = self.path('wants')
        os.makedirs(wants)
        os.symlink('/etc/systemd/system/orbit-mail-1025.socket', wants + '/orbit-mail-1025.socket')
        os.symlink('/usr/lib/systemd/system/other.socket', wants + '/other.socket')
        with mock.patch.object(seed, 'MAIL_WANTS', wants):
            self.assertEqual(seed.mail_links(), {wants + '/orbit-mail-1025.socket': '/etc/systemd/system/orbit-mail-1025.socket'})
        with mock.patch.object(seed, 'MAIL_WANTS', self.path('absent')):
            self.assertEqual(seed.mail_links(), {})

    def test_a_correct_link_is_left_alone_in_either_form_and_a_wrong_one_is_replaced(self):
        os.makedirs(self.path('certs'))
        relative, absolute, wrong = self.path('certs/rel.0'), self.path('certs/abs.0'), self.path('certs/wrong.0')
        os.symlink('ca.pem', relative)
        os.symlink(self.path('certs/ca.pem'), absolute)
        os.symlink('other.pem', wrong)
        before = {p: os.lstat(p).st_ino for p in (relative, absolute)}
        for path in (relative, absolute, wrong):
            seed.link(path, self.path('certs/ca.pem'))
        # Same inode: neither correct link was unlinked and made again, and the manifest names the file they resolve to.
        self.assertEqual({p: os.lstat(p).st_ino for p in (relative, absolute)}, before)
        self.assertEqual(os.readlink(relative), 'ca.pem')
        self.assertEqual(os.readlink(wrong), self.path('certs/ca.pem'))
        self.assertEqual(seed.held_target(relative), self.path('certs/ca.pem'))

    def test_a_failed_link_inspection_fails_instead_of_counting_as_missing(self):
        os.makedirs(self.path('plain'))
        Path(self.path('plain/file')).write_text('x')
        with self.assertRaises(OSError):
            seed.link(self.path('plain/file'), '/target')
        self.assertEqual(Path(self.path('plain/file')).read_text(), 'x')

    def test_the_agent_digest_reads_the_folder_and_its_links_from_disk_in_the_gateways_form(self):
        folder = self.path('agent')
        items = [{'folder': {'path': folder, 'files': [{'path': 'AGENTS.md', 'content': 'x\n'}, {'path': '.skills/a/SKILL.md', 'content': 's\n'}]}},
                 {'link': {'path': self.path('l'), 'target': folder + '/AGENTS.md', 'owner': {'uid': UID, 'gid': GID}}},
                 {'link': {'path': self.path('other'), 'target': '/etc/x', 'owner': {'uid': UID, 'gid': GID}}}]
        for item in items:
            seed.place(item, '')
        # RefreshDefaultAgentInstructions::digest hashes the same canonical JSON (RefreshDefaultAgentInstructionsTest).
        canonical = ('{"files":{".skills/a/SKILL.md":"%s","AGENTS.md":"%s"},"folder":"%s","links":{"%s":"%s"}}'
                     % (digest('s\n'), digest('x\n'), folder, self.path('l'), folder + '/AGENTS.md'))
        self.assertEqual(seed.agent_digest(items), digest(canonical))
        self.assertIsNone(seed.agent_digest(items[1:]))

    def test_an_unchanged_agent_folder_is_left_alone_and_a_changed_one_is_made_again(self):
        item = {'folder': {'path': self.path('agent'), 'files': [{'path': 'AGENTS.md', 'content': 'x\n'}]}}
        seed.place(item, '')
        before = os.stat(self.path('agent/AGENTS.md')).st_ino
        seed.place(item, '')
        self.assertEqual(os.stat(self.path('agent/AGENTS.md')).st_ino, before)
        item['folder']['files'][0]['content'] = 'y\n'
        seed.place(item, '')
        self.assertEqual(Path(self.path('agent/AGENTS.md')).read_text(), 'y\n')

    def test_a_seed_of_an_older_image_gets_the_github_token_units_in_the_folder_it_lacks(self):
        # An image before the GitHub read token has /etc/systemd/system but no timers.target.d.
        os.makedirs(self.path('etc/systemd/system'))
        drop_in = self.path('etc/systemd/system/timers.target.d/90-orbit-github-token.conf')
        item = {'file': {'path': drop_in, 'uid': UID, 'gid': GID, 'mode': '0644',
                         'content': '[Unit]\nWants=orbit-github-token.timer\n', 'parents': True}}

        seed.place(item, '')

        self.assertEqual(Path(drop_in).read_text(), '[Unit]\nWants=orbit-github-token.timer\n')
        self.assertEqual(os.stat(os.path.dirname(drop_in)).st_mode & 0o777, 0o755 if UID == 0 else 0o700)

    def test_the_manifest_records_the_services_digest_the_default_holds(self):
        manifest_path = self.path('etc/orbit/seed-manifest.json')
        stdin = io.StringIO(json.dumps({'items': [], 'ca': '', 'workspace': self.root, 'services_digest': 'd' * 64}))
        # Root owns the manifest in the default; the test user writes it as its own.
        write = seed.write
        own = mock.patch.object(seed, 'write', lambda path, data, _uid, _gid, mode: write(path, data, UID, GID, mode))
        with own, mock.patch.object(seed, 'MANIFEST', manifest_path), mock.patch.object(seed, 'units', lambda: []), \
                mock.patch.object(sys, 'stdin', stdin), mock.patch.object(sys, 'argv', ['seed']), contextlib.redirect_stdout(io.StringIO()):
            seed.main()

        # A clone's prepare reports it, and the Gateway skips the clone's services part when its own digest is the same.
        self.assertEqual(json.loads(Path(manifest_path).read_text())['services_digest'], 'd' * 64)

    def test_an_nss_entry_is_appended_once_and_the_manifest_keeps_the_stores_lines(self):
        home = self.path('home')
        os.makedirs(home)
        store = self.path('home/.pki/nssdb/pkcs11.txt')
        item = {'nss': {'home': home, 'directories': [self.path('home/.pki'), self.path('home/.pki/nssdb')], 'path': store,
                        'entry': 'library=/opt/p11-kit-trust.so\nname=Orbit\n', 'uid': UID, 'gid': GID, 'mode': '0600',
                        'directory_mode': '0700', 'library': 'p11-kit-modules', 'version': '1.0'}}
        seed.installed = lambda package: '1.0'

        seed.place(item, '')
        seed.place(item, '')

        self.assertEqual(Path(store).read_text(), 'library=/opt/p11-kit-trust.so\nname=Orbit\n')
        self.assertEqual(seed.record([item], '')['nss'][store], {'lines': ['library=/opt/p11-kit-trust.so', 'name=Orbit'], 'version': '1.0'})

    def test_a_clone_keeps_the_operator_tunnels_boot_unit_and_loses_the_defaults_other_orbit_units(self):
        goes = dict(seed.PURGE)['/etc/systemd/system/multi-user.target.wants']

        self.assertTrue(goes('orbit-process-3.service'))
        self.assertFalse(goes('orbit-inner-fleet-tunnel.service'))

    def test_the_bundle_records_each_certificate_by_the_digest_of_its_body(self):
        pem = '-----BEGIN CERTIFICATE-----\nAAAA\nBBBB\n-----END CERTIFICATE-----\n'

        self.assertEqual(seed.certificates(pem + pem), [digest('AAAABBBB')])

    def test_folder_held_rejects_unreadable_file_and_untraversable_skill_directory(self):
        with tempfile.TemporaryDirectory() as root:
            base = Path(root) / 'agent'
            skill = base / '.skills' / 'demo'
            skill.mkdir(parents=True)
            agents = base / 'AGENTS.md'
            agents.write_text('hello\n')
            item = {'path': str(base), 'files': [{'path': 'AGENTS.md', 'content': 'hello\n'}]}

            os.chmod(base, 0o755)
            os.chmod(base / '.skills', 0o755)
            os.chmod(skill, 0o755)
            os.chmod(agents, 0o644)
            self.assertTrue(seed.folder_held(item))

            os.chmod(agents, 0o600)
            self.assertFalse(seed.folder_held(item))
            os.chmod(agents, 0o644)

            os.chmod(skill, 0o700)
            self.assertFalse(seed.folder_held(item))
            os.chmod(skill, 0o755)

    def test_link_comparison_uses_real_parent_directory_when_parent_is_a_symlink(self):
        with tempfile.TemporaryDirectory() as root:
            home = Path(root) / 'home'
            real_claude = home / '.config' / 'claude'
            agent_dir = home / '.config' / 'orbit' / 'agent'
            real_claude.mkdir(parents=True)
            agent_dir.mkdir(parents=True)
            (agent_dir / 'AGENTS.md').write_text('hello\n')
            os.symlink(str(real_claude), str(home / '.claude'))

            link_path = str(home / '.claude' / 'CLAUDE.md')
            target = str(agent_dir / 'AGENTS.md')

            # Relative target valid from ~/.config/claude (real parent) is kept untouched.
            os.symlink('../orbit/agent/AGENTS.md', link_path)
            before = os.lstat(link_path).st_ino
            seed.link(link_path, target)
            self.assertEqual(os.lstat(link_path).st_ino, before)

            # Relative target that only looks right lexically from ~/.claude is dangling and must be replaced.
            os.unlink(link_path)
            os.symlink('../.config/orbit/agent/AGENTS.md', link_path)
            seed.link(link_path, target)
            self.assertEqual(os.readlink(link_path), target)

    def test_folder_held_rejects_posix_acl_xattr(self):
        with tempfile.TemporaryDirectory() as root:
            base = Path(root) / 'agent'
            (base / '.skills').mkdir(parents=True)
            agents = base / 'AGENTS.md'
            agents.write_text('hello\n')
            os.chmod(base, 0o755)
            os.chmod(base / '.skills', 0o755)
            os.chmod(agents, 0o644)
            item = {'path': str(base), 'files': [{'path': 'AGENTS.md', 'content': 'hello\n'}]}

            with mock.patch.object(seed.os, 'listxattr', return_value=[]):
                self.assertTrue(seed.folder_held(item))
            with mock.patch.object(seed.os, 'listxattr', side_effect=lambda p, **_: ['system.posix_acl_access'] if p == str(agents) else []):
                self.assertFalse(seed.folder_held(item))

    def test_link_comparison_preserves_relative_link_matching_symlinked_absolute_target(self):
        with tempfile.TemporaryDirectory() as root:
            store = Path(root) / 'cert-store'
            store.mkdir()
            (store / 'root.pem').write_text('pem\n')
            certs = Path(root) / 'certs'
            os.symlink(str(store), str(certs))
            link_path = str(certs / 'a.0')
            os.symlink('root.pem', link_path)

            before = os.lstat(link_path).st_ino
            seed.link(link_path, str(certs / 'root.pem'))
            self.assertEqual(os.lstat(link_path).st_ino, before)
            self.assertEqual(os.readlink(link_path), 'root.pem')

    def test_folder_rebuild_strips_inherited_posix_acl_and_verifies_readability(self):
        with tempfile.TemporaryDirectory() as root:
            base = Path(root) / 'agent'
            item = {'folder': {'path': str(base), 'files': [{'path': 'AGENTS.md', 'content': 'hello\n'}]}}
            stripped = []
            with mock.patch.object(seed.os, 'removexattr', side_effect=lambda p, a, **_: stripped.append((p, a))):
                seed.place(item, '')
            self.assertIn((str(base), 'system.posix_acl_access'), stripped)
            self.assertIn((str(base), 'system.posix_acl_default'), stripped)
            self.assertIn((str(base / 'AGENTS.md'), 'system.posix_acl_access'), stripped)
            self.assertEqual(os.lstat(base).st_mode & 0o777, 0o755)
            self.assertEqual(os.lstat(base / 'AGENTS.md').st_mode & 0o777, 0o644)

    def test_link_comparison_resolves_dotdot_after_target_directory_symlink(self):
        with tempfile.TemporaryDirectory() as root:
            root_path = Path(root)
            store = root_path / 'data' / 'cert-store'
            store.mkdir(parents=True)
            (root_path / 'data' / 'outside.pem').write_text('data\n')
            (root_path / 'outside.pem').write_text('root\n')
            os.symlink(str(store), str(root_path / 'certs'))

            link_path = str(root_path / 'a.0')
            # certs/../outside.pem resolves to data/outside.pem, NOT root/outside.pem.
            self.assertEqual(seed.resolved(link_path, str(root_path / 'certs' / '..' / 'outside.pem')),
                             str(root_path / 'data' / 'outside.pem'))
            self.assertNotEqual(seed.resolved(link_path, str(root_path / 'certs' / '..' / 'outside.pem')),
                                seed.resolved(link_path, str(root_path / 'outside.pem')))

    def test_agent_digest_records_links_when_config_directory_is_a_symlink(self):
        with tempfile.TemporaryDirectory() as root:
            home = Path(root) / 'home'
            real_cfg = Path(root) / 'real-config'
            (real_cfg / 'orbit' / 'agent' / '.skills').mkdir(parents=True)
            home.mkdir()
            os.symlink(str(real_cfg), str(home / '.config'))

            folder = str(home / '.config' / 'orbit' / 'agent')
            link_path = str(home / '.claude' / 'CLAUDE.md')
            items = [
                {'folder': {'path': folder, 'files': [{'path': 'AGENTS.md', 'content': 'hi\n'}]}},
                {'link': {'path': link_path, 'target': folder + '/AGENTS.md', 'owner': {'uid': UID, 'gid': GID}}},
            ]
            for item in items:
                seed.place(item, '')

            expected = digest(json.dumps({
                'files': {'AGENTS.md': digest('hi\n')},
                'folder': folder,
                'links': {link_path: folder + '/AGENTS.md'},
            }, sort_keys=True, separators=(',', ':')))
            self.assertEqual(seed.agent_digest(items), expected)

    def test_link_rewrites_untraversable_intermediate_dir_and_trailing_slash_on_file(self):
        with tempfile.TemporaryDirectory() as root:
            root_path = Path(root)
            target_file = root_path / 'AGENTS.md'
            target_file.write_text('hello\n')
            reg_file = root_path / 'compat'
            link_path = str(root_path / 'CLAUDE.md')

            # Missing intermediate directory before `..` must be treated as broken and rewritten.
            os.symlink('compat/../AGENTS.md', link_path)
            seed.link(link_path, str(target_file))
            self.assertEqual(os.readlink(link_path), str(target_file))

            # Regular-file intermediate component before `..` must be treated as broken and rewritten.
            reg_file.write_text('not a dir\n')
            os.unlink(link_path)
            os.symlink('compat/../AGENTS.md', link_path)
            seed.link(link_path, str(target_file))
            self.assertEqual(os.readlink(link_path), str(target_file))

            # Trailing slash on a regular-file target must be treated as broken and rewritten.
            os.unlink(link_path)
            os.symlink('AGENTS.md/', link_path)
            seed.link(link_path, str(target_file))
            self.assertEqual(os.readlink(link_path), str(target_file))

    def test_link_rewrites_untraversable_0700_dir_and_symlink_loop_in_held_target(self):
        with tempfile.TemporaryDirectory() as root:
            root_path = Path(root)
            os.chmod(root_path, 0o755)
            target_file = root_path / 'AGENTS.md'
            target_file.write_text('hello\n')
            restricted = root_path / 'restricted'
            restricted.mkdir()
            os.chmod(restricted, 0o700)
            link_path = str(root_path / 'CLAUDE.md')

            # Untraversable intermediate directory (0600) before `..` must be rewritten.
            os.chmod(restricted, 0o600)
            os.symlink('restricted/../AGENTS.md', link_path)
            seed.link(link_path, str(target_file))
            self.assertEqual(os.readlink(link_path), str(target_file))
            os.chmod(restricted, 0o755)

            # Symlink loop in held target must be rewritten rather than raising.
            loop_dir = root_path / 'loop'
            os.symlink('loop', str(loop_dir))
            os.unlink(link_path)
            os.symlink('loop/AGENTS.md', link_path)
            seed.link(link_path, str(target_file))
            self.assertEqual(os.readlink(link_path), str(target_file))

    def test_link_hop_limit_counts_held_link_itself(self):
        with tempfile.TemporaryDirectory() as root:
            root_path = Path(root)
            os.chmod(root_path, 0o755)
            real_dir = root_path / 'real'
            real_dir.mkdir()
            target_file = real_dir / 'AGENTS.md'
            target_file.write_text('hello\n')
            # Chain of 40 symlinks: s40 -> s39 -> ... -> s1 -> real
            os.symlink(str(real_dir), str(root_path / 's1'))
            for i in range(2, 41):
                os.symlink(str(root_path / f's{i - 1}'), str(root_path / f's{i}'))

            link_path = str(root_path / 'CLAUDE.md')
            # 39 intermediate symlinks + held link = 40 total hops -> preserved.
            os.symlink('s39/AGENTS.md', link_path)
            before = os.lstat(link_path).st_ino
            seed.link(link_path, str(target_file))
            self.assertEqual(os.lstat(link_path).st_ino, before)

            # 40 intermediate symlinks + held link = 41 total hops (ELOOP) -> rewritten.
            os.unlink(link_path)
            os.symlink('s40/AGENTS.md', link_path)
            seed.link(link_path, str(target_file))
            self.assertEqual(os.readlink(link_path), str(target_file))

    def test_link_uses_effective_consumer_access(self):
        with tempfile.TemporaryDirectory() as root:
            root_path = Path(root)
            folder = root_path / 'agent'
            (folder / '.skills').mkdir(parents=True)
            target_file = folder / 'AGENTS.md'
            target_file.write_text('hello\n')
            sub = root_path / 'sub'
            sub.mkdir()
            link_path = str(root_path / 'CLAUDE.md')

            # When consumer cannot open `link_path` (e.g. ~/.claude owned by www-data 0700), held link is rewritten
            # and is NOT certified in agent_digest.
            os.symlink('agent/AGENTS.md', link_path)
            with mock.patch.object(seed, 'stat_as', return_value=None):
                items = [
                    {'folder': {'path': str(folder), 'files': [{'path': 'AGENTS.md', 'content': 'hello\n'}]}},
                    {'link': {'path': link_path, 'target': str(target_file)}},
                ]
                expected_no_link = digest(json.dumps({
                    'files': {'AGENTS.md': digest('hello\n')},
                    'folder': str(folder),
                    'links': {},
                }, sort_keys=True, separators=(',', ':')))
                self.assertEqual(seed.agent_digest(items), expected_no_link)
                seed.link(link_path, str(target_file))
            self.assertEqual(os.readlink(link_path), str(target_file))

            # When consumer CAN open `link_path` (matching dev/ino), held link is preserved.
            os.unlink(link_path)
            os.symlink('sub/../agent/AGENTS.md', link_path)
            before = os.lstat(link_path).st_ino
            st = os.stat(target_file)
            with mock.patch.object(seed, 'stat_as', return_value=(st.st_dev, st.st_ino)):
                seed.link(link_path, str(target_file))
            self.assertEqual(os.lstat(link_path).st_ino, before)

    def test_link_shared_hop_budget_counts_containing_dir_and_relative_target(self):
        with tempfile.TemporaryDirectory() as root:
            root_path = Path(root)
            os.chmod(root_path, 0o755)
            real_dir = root_path / 'real'
            real_dir.mkdir()
            target_file = real_dir / 'AGENTS.md'
            target_file.write_text('hello\n')
            # 1 symlink in containing dir: alias -> real_parent
            real_parent = root_path / 'parent'
            real_parent.mkdir()
            os.symlink(str(real_parent), str(root_path / 'alias'))
            # Chain of 39 symlinks inside real_parent: s39 -> ... -> s1 -> real
            os.symlink(str(real_dir), str(real_parent / 's1'))
            for i in range(2, 40):
                os.symlink(str(real_parent / f's{i - 1}'), str(real_parent / f's{i}'))

            link_path = str(root_path / 'alias' / 'CLAUDE.md')
            # 1 (alias) + 1 (held link) + 38 (s38) = 40 total hops -> preserved.
            os.symlink('s38/AGENTS.md', link_path)
            before = os.lstat(link_path).st_ino
            seed.link(link_path, str(target_file))
            self.assertEqual(os.lstat(link_path).st_ino, before)

            # 1 (alias) + 1 (held link) + 39 (s39) = 41 total hops (ELOOP) -> rewritten.
            os.unlink(link_path)
            os.symlink('s39/AGENTS.md', link_path)
            seed.link(link_path, str(target_file))
            self.assertEqual(os.readlink(link_path), str(target_file))

    def test_agent_digest_aligns_with_link_for_chained_instruction_symlink(self):
        with tempfile.TemporaryDirectory() as root:
            home = Path(root) / 'home'
            folder = home / '.config' / 'orbit' / 'agent'
            (folder / '.skills').mkdir(parents=True)
            (home / '.codex').mkdir(parents=True)
            (home / '.claude').mkdir(parents=True)
            agents = folder / 'AGENTS.md'
            agents.write_text('hello\n')
            codex_link = str(home / '.codex' / 'AGENTS.md')
            claude_link = str(home / '.claude' / 'CLAUDE.md')
            os.symlink(str(agents), codex_link)
            os.symlink('../.codex/AGENTS.md', claude_link)

            items = [
                {'folder': {'path': str(folder), 'files': [{'path': 'AGENTS.md', 'content': 'hello\n'}]}},
                {'link': {'path': codex_link, 'target': str(agents)}},
                {'link': {'path': claude_link, 'target': str(agents)}},
            ]
            before = os.lstat(claude_link).st_ino
            seed.link(claude_link, str(agents))
            self.assertEqual(os.lstat(claude_link).st_ino, before)
            expected = digest(json.dumps({
                'files': {'AGENTS.md': digest('hello\n')},
                'folder': str(folder),
                'links': {codex_link: str(agents), claude_link: str(agents)},
            }, sort_keys=True, separators=(',', ':')))
            self.assertEqual(seed.agent_digest(items), expected)

    def test_ca_links_use_non_root_reader_and_omit_unreadable_from_manifest(self):
        with tempfile.TemporaryDirectory() as root:
            root_path = Path(root)
            certs = root_path / 'certs'
            certs.mkdir()
            (certs / 'ca-certificates.crt').write_text('')
            crt = root_path / 'orbit.crt'
            crt.write_text('pem\n')
            named = certs / 'orbit.pem'
            os.symlink(str(crt), str(named))
            item = {'trust': {'path': str(crt), 'hash_directory': str(certs), 'uid': UID, 'gid': GID, 'mode': '0644'}}
            with mock.patch.object(seed, 'subject_hash', return_value='12345678'), \
                    mock.patch.object(seed, 'stat_as', return_value=None):
                recorded = seed.record([item], 'pem\n')
            self.assertNotIn(str(named), recorded['links'])


if __name__ == '__main__':
    unittest.main()
