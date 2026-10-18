"""Exact Incus Debian artifacts use the recipe installer and mirror, on Nodes and images."""
import copy
import json
from pathlib import Path
import runpy
import subprocess
import tempfile
import unittest
from unittest.mock import patch

from test_recipe_versions import recipe, image

ROOT = Path(__file__).resolve().parents[4]
build = runpy.run_path(str(ROOT / 'bin/php-build'))
DOCUMENT = json.loads((ROOT / 'apps/gateway/resources/machine-software/recipe.json').read_text())
PIN = DOCUMENT['tools']['incus']['artifacts']['amd64']['version']


class IncusRecipeTest(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.apt = Path(work.name)
        (self.apt / 'sources.list.d').mkdir()
        (self.apt / 'preferences.d').mkdir()
        self.tools = copy.deepcopy({name: DOCUMENT['tools'][name] for name in recipe.INCUS_PACKAGES})
        for pin in self.tools.values():
            pin['version'] = PIN
        self.payload = {'tools': self.tools, 'profile': 'base', 'architecture': 'amd64',
                        'snapshot': DOCUMENT['ubuntu']['snapshot']}
        self.installed = dict.fromkeys(self.tools, '6.0.5-8')
        self.commands = []
        for module in (recipe, image):
            for key, value in [('APT_ETC', self.apt), ('POLICY', self.apt / 'policy')]:
                fake = patch.object(module, key, value)
                fake.start()
                self.addCleanup(fake.stop)

    def command(self, argv, **kwargs):
        self.commands.append(argv)
        if argv[:2] == ['dpkg', '--compare-versions']:
            return subprocess.run(argv, capture_output=True, text=True)
        output = ''
        if argv[:2] == ['dpkg-deb', '-f']:
            output = '\n'.join([Path(argv[2]).stem, PIN, 'amd64'])
        elif argv[:2] == ['apt-get', 'install'] and '--simulate' not in argv:
            self.installed.update(dict.fromkeys(self.tools, PIN))
        return subprocess.CompletedProcess(argv, 0, output, '')

    def test_nodes_and_images_install_all_three_packages_and_keep_exact_preferences(self):
        for module in (recipe, image):
            with self.subTest(module=module.__name__):
                self.installed = dict.fromkeys(self.tools, '6.0.5-8')
                self.commands = []
                with patch.object(module, 'packages', side_effect=lambda: self.installed.copy()), \
                     patch.object(module, 'run', side_effect=self.command), \
                     patch.object(module, 'ubuntu_origin', return_value=True), \
                     patch.object(module, 'active_services', return_value=set()), \
                     patch.object(module, 'configure_incus_runtime'), \
                     patch.object(module.pwd, 'getpwnam', return_value=None), \
                     patch.object(module, 'publish', side_effect=lambda path, data, *args: Path(path).write_bytes(data)), \
                     patch.object(module, 'download', side_effect=lambda pin, arch, path: path):
                    module.apply(self.payload) if module is recipe else module.image_packages(self.payload)
                installs = [argv for argv in self.commands if argv[:2] == ['apt-get', 'install'] and '--simulate' not in argv]
                self.assertEqual(len(installs), 1)
                self.assertEqual({Path(arg).stem for arg in installs[0] if arg.endswith('.deb')}, set(self.tools))
                self.assertEqual(json.loads((self.apt / 'orbit-incus.json').read_text()), self.installed)
                preferences = (self.apt / 'preferences.d/orbit-incus').read_text()
                for name in self.tools:
                    self.assertIn(f'Package: {name}\nPin: version {PIN}\n', preferences)

    def test_foreign_packages_and_downgrades_are_refused_before_install(self):
        for installed, trusted in [('1:7.0.0-vendor1', False), ('1:7.0.2-ubuntu26.04-202610180000', True)]:
            with self.subTest(installed=installed), patch.object(recipe, 'run', side_effect=self.command), \
                 patch.object(recipe, 'ubuntu_origin', return_value=trusted):
                report = recipe.assess(self.tools, dict.fromkeys(self.tools, installed))
                with self.assertRaisesRegex(recipe.RecipeFailure, 'origin:incus'):
                    recipe.supported(report)
                self.assertFalse(any(argv[:2] == ['apt-get', 'install'] for argv in self.commands))

    def test_incomplete_package_set_is_refused(self):
        del self.payload['tools']['incus-client']
        with self.assertRaisesRegex(recipe.RecipeFailure, 'incus:incomplete'):
            recipe.configure_incus(self.payload)

    def test_old_firmware_names_use_bundled_firmware_and_preserve_nvram(self):
        for architecture in ('amd64', 'arm64'):
            with self.subTest(architecture=architecture), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                firmware = root / 'opt/incus/share/qemu'
                firmware.mkdir(parents=True)
                for name in ('OVMF_CODE.4MB.fd', 'OVMF_VARS.4MB.fd', 'OVMF_VARS.4MB.ms.fd'):
                    (firmware / name).write_bytes(b'pinned firmware')
                payload = dict(self.payload, architecture=architecture)
                with patch.object(recipe, 'packages', return_value={}):
                    recipe.configure_incus_runtime(payload, root)
                    recipe.configure_incus_runtime(payload, root)
                legacy = 'OVMF_CODE_4M.ms.fd' if architecture == 'amd64' else 'AAVMF_CODE.fd'
                self.assertEqual((firmware / legacy).resolve(), (firmware / 'OVMF_CODE.4MB.fd').resolve())
                (firmware / legacy).unlink()
                (firmware / legacy).write_bytes(b'foreign firmware')
                with patch.object(recipe, 'packages', return_value={}), self.assertRaisesRegex(recipe.RecipeFailure, 'incus:firmware'):
                    recipe.configure_incus_runtime(payload, root)

    def test_removes_only_the_obsolete_agent_and_uses_the_pinned_binary(self):
        root = self.apt / 'root'
        firmware = root / 'opt/incus/share/qemu'
        firmware.mkdir(parents=True)
        for name in ('OVMF_CODE.4MB.fd', 'OVMF_VARS.4MB.fd', 'OVMF_VARS.4MB.ms.fd'):
            (firmware / name).touch()
        (root / 'opt/incus/agent').mkdir(parents=True)
        setup = root / 'usr/libexec/incus/incus-agent-setup'
        setup.parent.mkdir(parents=True)
        setup.write_bytes(b'#!/bin/sh\n# drive setup\n')
        unit = root / 'usr/lib/systemd/system/incus-agent.service'
        unit.parent.mkdir(parents=True)
        unit.write_text('[Service]\nWorkingDirectory=-/run/incus_agent\nExecStartPre=/usr/libexec/incus/incus-agent-setup\nExecStart=/usr/libexec/incus/incus-agent\n')
        (root / 'etc/systemd/system').mkdir(parents=True)
        (root / 'etc/udev/rules.d').mkdir(parents=True)
        rule = root / 'usr/lib/udev/rules.d/60-incus-agent.rules'
        rule.parent.mkdir(parents=True)
        rule.write_text('SYMLINK=="virtio-ports/org.linuxcontainers.incus", TAG+="systemd", ENV{SYSTEMD_WANTS}+="incus-agent.service"\n')
        with patch.object(recipe, 'packages', return_value={'incus-agent': '6.0.5-8'}), \
             patch.object(recipe, 'ubuntu_origin', return_value=True), \
             patch.object(recipe, 'binary_version', return_value='7.0.1'), \
             patch.object(recipe, 'run', side_effect=self.command), \
             patch.object(recipe.os, 'chown'), \
             patch.object(recipe, 'safe_directory', side_effect=Path):
            recipe.configure_incus_runtime(self.payload, root)
        self.assertEqual((root / 'opt/incus/agent/orbit-agent-setup').read_bytes(), setup.read_bytes())
        service = (root / 'etc/systemd/system/incus-agent.service').read_text()
        self.assertIn('ExecStart=/opt/incus/agent/incus-agent.linux.x86_64\n', service)
        self.assertIn('WorkingDirectory=-/run/incus_agent', service)
        self.assertEqual((root / 'etc/udev/rules.d/60-incus-agent.rules').read_bytes(), rule.read_bytes())
        self.assertIn(['dpkg', '--remove', 'incus-agent'], self.commands)
        with patch.object(recipe, 'run', return_value=subprocess.CompletedProcess([], 0, '', '')):
            self.assertEqual(recipe.services_for(['incus-agent'], {'incus-agent.service'}), ['incus-agent.service'])


class IncusBumpTest(unittest.TestCase):
    def indexes(self):
        indexes = {}
        for arch in DOCUMENT['architectures']:
            indexes[arch] = '\n\n'.join('\n'.join([
                'Package: ' + name, 'Architecture: ' + arch,
                'Version: ' + pin['artifacts'][arch]['version'],
                'Filename: ' + pin['artifacts'][arch]['url'].split('lts-7.0/', 1)[1],
                'SHA256: ' + pin['artifacts'][arch]['sha256']])
                for name, pin in DOCUMENT['tools'].items() if name in recipe.INCUS_PACKAGES)
        return indexes

    def test_selects_architecture_versions_and_ignores_feature_releases(self):
        document = copy.deepcopy(DOCUMENT)
        indexes = self.indexes()
        indexes['amd64'] += '\n\nPackage: incus\nArchitecture: amd64\nVersion: 1:7.1.0-ubuntu26.04-202610010000\n'
        self.assertEqual(build['bump_incus_recipe'](document, indexes), [])
        self.assertEqual(document['tools']['incus']['version'], '7.0.1')

    def test_partial_build_and_untrusted_paths_do_not_change_pins(self):
        for damaged in (self.indexes()['arm64'].replace('Package: incus-client', 'Package: absent'),
                        self.indexes()['arm64'].replace('pool/main/i/incus/', '../../')):
            document = copy.deepcopy(DOCUMENT)
            indexes = self.indexes()
            indexes['arm64'] = damaged
            with self.assertRaises(build['BuildError']):
                build['bump_incus_recipe'](document, indexes)
            self.assertEqual(document, DOCUMENT)


if __name__ == '__main__':
    unittest.main()
