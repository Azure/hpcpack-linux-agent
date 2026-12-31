#!/usr/bin/env python3
"""Tests how setup.py and the VM extension handle the cluster key: installers.py <build directory>. See run.sh."""

import glob
import io
import json
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import types
import unittest
from unittest import mock

BUILD = os.path.abspath(sys.argv.pop(1))
KEY = 'secret'


def load(path, **modules):
    module = types.ModuleType(os.path.basename(path))
    module.__file__ = path
    with mock.patch.dict(sys.modules, modules), open(path) as f:
        exec(compile(f.read(), path, 'exec'), module.__dict__)
    return module


def read(path):
    with open(path) as f:
        return json.load(f)


class InstallerTest(unittest.TestCase):
    def setUp(self):
        self.root = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, self.root)
        self.config = os.path.join(self.root, 'nodemanager.json')
        self.addCleanup(os.umask, os.umask(0o022))
        self.write(self.config)

    def write(self, path, **values):
        with open(path, 'w') as f:
            json.dump(dict({'ClusterAuthenticationKey': KEY, 'Custom': 1}, **values), f)

    def assert_private(self, *paths):
        for path in paths:
            self.assertEqual(oct(os.stat(path).st_mode & 0o777), oct(0o600), path)


class SetupTest(InstallerTest):
    def setUp(self):
        super().setUp()
        # setup.py updates from the directory it is in.
        self.package = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, self.package)
        shutil.copy(BUILD + '/hpcnodeagent/setup.py', self.package)
        with tarfile.open(self.package + '/hpcnodeagent.tar.gz', 'w:gz') as tar:
            tar.add(BUILD + '/hpcnodeagent', '.')
        self.setup = load(self.package + '/setup.py')
        self.setup.InstallRoot = self.root
        self.setup.SetupLogFile = os.path.join(self.package, 'log')
        self.setup.DistroName, self.setup.DistroVersion = 'ubuntu', '24.04'
        self.setup.is_hpcagent_installed = lambda: True
        self.commands = []
        run = self.setup.Run
        self.setup.Run = lambda c, chk_err=True: run(c, chk_err) if 'chmod' in c or 'rm -rf' in c else self.commands.append(c)

    def test_update_repairs_permissions(self):
        os.mkdir(self.root + '/certs')
        for name in ('nodemanager.pem', 'nodemanager_rsa.key'):
            open(self.root + '/certs/' + name, 'w').close()
        self.write(self.root + '/nodemanager_backup.json')
        open(self.root + '/EndTask.sh', 'w').close()
        with mock.patch.object(self.setup.shutil, 'move'), mock.patch.object(sys, 'argv', ['setup.py', '-update']):
            self.setup.update()
        self.assert_private(self.config, self.root + '/nodemanager_backup.json')
        self.assertEqual(read(self.config), {'ClusterAuthenticationKey': KEY, 'Custom': 1})
        self.assertFalse(os.path.exists(self.root + '/EndTask.sh'))
        self.assertTrue(os.access(self.root + '/nodemanager', os.X_OK))

    def test_update_leaves_an_unsupported_machine_alone(self):
        os.mkdir(self.root + '/certs')
        for name in ('certs/nodemanager.pem', 'certs/nodemanager_rsa.key', 'nodemanager'):
            open(os.path.join(self.root, name), 'w').close()
        broken = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, broken)
        shutil.copy(BUILD + '/hpcnodeagent/nodemanager', broken)
        for version in ('3', '1.1'):
            # What the dynamic linker does if a library is missing
            with open(broken + '/nodemanager-openssl' + version, 'w') as f:
                f.write('#!/bin/sh\nexit 127\n')
        with tarfile.open(self.package + '/hpcnodeagent.tar.gz', 'w:gz') as tar:
            tar.add(broken, '.')
        with mock.patch.object(sys, 'argv', ['setup.py', '-update']), self.assertRaises(SystemExit) as error:
            self.setup.update()
        self.assertEqual((error.exception.code, self.commands), (1, []))
        self.assertTrue(os.path.exists(self.root + '/nodemanager'))
        with open(self.setup.SetupLogFile) as f:
            self.assertIn('needs OpenSSL 3', f.read())

    def test_update_rejects_the_package_of_an_earlier_version(self):
        os.mkdir(self.root + '/certs')
        for name in ('certs/nodemanager.pem', 'certs/nodemanager_rsa.key'):
            open(os.path.join(self.root, name), 'w').close()
        with tarfile.open(self.package + '/hpcnodeagent.tar.gz', 'w:gz') as tar:
            tar.add(BUILD + '/hpcnodeagent/nodemanager', './nodemanager')
        with mock.patch.object(sys, 'argv', ['setup.py', '-update']), self.assertRaises(SystemExit) as error:
            self.setup.update()
        self.assertEqual((error.exception.code, self.commands), (1, []))
        with open(self.setup.SetupLogFile) as f:
            self.assertIn('earlier version', f.read())

    def test_updatekey(self):
        with mock.patch.object(sys, 'argv', ['setup.py', '-updatekey']):
            with mock.patch.object(sys, 'stdin', io.StringIO('new-key\n')):
                self.setup.updatekey()
            self.assertEqual(read(self.config), {'ClusterAuthenticationKey': 'new-key', 'Custom': 1})
            self.assert_private(self.config)
            self.assertIn('restart', self.commands[-1])
            for bad in ('\n', 'a b\n'):
                with mock.patch.object(sys, 'stdin', io.StringIO(bad)), self.assertRaises(SystemExit):
                    self.setup.updatekey()
        self.assertEqual(read(self.config)['ClusterAuthenticationKey'], 'new-key')
        with open(self.setup.SetupLogFile) as f:
            self.assertNotIn('new-key', f.read())


class Exit(Exception):
    pass


class ExtensionTest(InstallerTest):
    def setUp(self):
        super().setUp()
        self.extension = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, self.extension)
        shutil.copytree(BUILD + '/linuxnodeagent2016u1/bin', self.extension + '/bin')
        self.addCleanup(os.chdir, os.getcwd())
        os.chdir(self.extension)
        self.backup = os.path.join(self.extension, 'nodemanager.json')

        self.settings = {'publicSettings': {'ClusterConnectionString': 'hn1'}, 'protectedSettings': {}}
        self.new_settings = True
        self.handler = mock.Mock()
        self.handler._context._config = {'runtimeSettings': [{'handlerSettings': self.settings}]}
        self.handler.is_current_config_seq_greater_inused = lambda: self.new_settings
        self.handler.do_exit.side_effect = Exit
        waagent = mock.Mock()
        waagent.RunGetOutput = lambda c, chk_err=True: (0, subprocess.check_output(c, shell=True))
        fakes = {name: mock.MagicMock() for name in (
            'Utils', 'Utils.HandlerUtil', 'azurelinuxagent', 'azurelinuxagent.common', 'azurelinuxagent.common.osutil',
            'azurelinuxagent.common.version')}
        fakes['Utils.WAAgentUtil'] = mock.Mock(waagent=waagent)
        self.module = load(BUILD + '/linuxnodeagent2016u1/hpcnodemanager.py', **fakes)
        self.module.InstallRoot = self.root
        self.module.DaemonPidFilePath = self.root + '/pid'
        self.module.parse_context = lambda operation: self.handler
        self.module.cleanup_host_entries = lambda: None

    def run_operation(self, operation):
        self.handler.do_exit.reset_mock()
        with self.assertRaises(Exit):
            getattr(self.module, operation)()
        self.assertEqual(self.handler.do_exit.call_args_list[0][0][0], 0, self.handler.do_exit.call_args_list)

    def test_install_and_update(self):
        self.run_operation('update')
        self.assert_private(self.backup)
        self.run_operation('install')
        self.assert_private(self.config, self.backup)
        for path in (self.config, self.backup):
            self.assertEqual((read(path)['ClusterAuthenticationKey'], read(path)['Custom']), (KEY, 1))
            self.assertIn('hn1', read(path)['NamingServiceUri'][0])
        self.assertTrue(os.access(self.root + '/nodemanager', os.X_OK))
        self.assertEqual(glob.glob(self.root + '/tmp*') + glob.glob(self.extension + '/tmp*'), [])

    def test_unsupported_machine(self):
        self.module.waagent.RunGetOutput = lambda c, chk_err=True: (1, 'needs OpenSSL 3')
        before = os.listdir(self.root)
        for operation in ('update', 'install'):
            self.handler.do_exit.reset_mock()
            with self.assertRaises(Exit):
                getattr(self.module, operation)()
            self.assertEqual(self.handler.do_exit.call_args[0][0], 1)
            self.assertIn('needs OpenSSL 3', self.handler.do_exit.call_args[0][4])
        self.assertEqual(os.listdir(self.root), before)
        self.assertFalse(os.path.exists(self.backup))

    def test_enable_applies_new_settings_once(self):
        self.settings['protectedSettings'] = {'AuthenticationKey': 'rotated'}
        with mock.patch.object(self.module.subprocess, 'Popen') as process, mock.patch.object(self.module.time, 'sleep'):
            process.return_value.pid = 1
            process.return_value.poll.return_value = None
            self.new_settings = False
            self.run_operation('enable')
            self.assertEqual(read(self.config)['ClusterAuthenticationKey'], KEY)
            self.assert_private(self.config, self.backup)
            self.new_settings = True
            self.run_operation('enable')
        self.assertEqual(read(self.config), {'ClusterAuthenticationKey': 'rotated', 'Custom': 1})
        self.assertEqual(read(self.backup)['ClusterAuthenticationKey'], 'rotated')

    def test_enable_only_restarts_the_agent_for_a_change(self):
        self.module._is_nodemanager_daemon = lambda pid: True
        for new_settings, folder, is_restarted in (
                (False, self.extension, False), (True, self.extension, True), (False, '/', True)):
            daemon = subprocess.Popen(['sleep', '60'], cwd=folder, start_new_session=True)
            self.addCleanup(daemon.kill)
            open(self.module.DaemonPidFilePath, 'w').close()
            self.module.waagent.GetFileContents = lambda path: str(daemon.pid)
            self.new_settings = new_settings
            with mock.patch.object(self.module.subprocess, 'Popen') as process, \
                    mock.patch.object(self.module.time, 'sleep'):
                process.return_value.pid = 1
                process.return_value.poll.return_value = None
                self.run_operation('enable')
                self.assertEqual(process.called, is_restarted)
            if is_restarted:
                self.assertEqual(daemon.wait(10), -9)
            else:
                self.assertIsNone(daemon.poll())


if __name__ == '__main__':
    unittest.main(verbosity=2)