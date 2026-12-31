#!/usr/bin/env python3
"""End-to-end test of the node agent against a fake head node.

Run as root in a disposable container, as it creates users and control groups:
    docker run --rm --privileged --cgroupns=private -v ...:/work <image> python3 /work/integration.py <directory of the agent>
Needs Python 3.5+, bash, openssl, and sudo or su.
"""

import json
import os
import pwd
import re
import shutil
import socket
import ssl
import struct
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, HTTPServer

AGENT = os.path.abspath(sys.argv.pop(1))
KEY = 'test-key'
ROOT = '/opt/hpcnodemanager'
NODE = socket.gethostname().split('.')[0].upper()
NODE_ID = '39355b92-3f7e-4e0e-8915-07589991ba83'
CGROUPS = '/sys/fs/cgroup'


class HeadNode(BaseHTTPRequestHandler):
    requests = []
    lock = threading.Condition()
    on_completion = staticmethod(lambda body: None)
    knows_names = True

    def handle_request(self):
        if self.connection.version() == 'TLSv1.3':
            # What Windows does, as the agent does not support post-handshake authentication
            self.close_connection = True
            return
        length = int(self.headers.get('Content-Length', 0))
        body = json.loads(self.rfile.read(length).decode()) if length else None
        with self.lock:
            self.requests.append((self.path, self.headers, body))
            self.lock.notify_all()
        if self.path.endswith('/taskcompleted') and self.on_completion(body) is False:
            self.close_connection = True
            return
        reply, headers = 1000, {}
        if '/resolve/' in self.path:
            reply = '127.0.0.1' if self.knows_names else ''
        elif self.path.endswith('/hostsfile'):
            reply, headers = [{'Name': 'FAKENODE', 'Address': '10.1.2.3'}], {'UpdateId': 'one'}
        elif self.path.endswith('/getinstanceids'):
            reply = list(range(100, 100 + len(body)))
        elif self.path.endswith('/registerrequested'):
            reply = -1
        data = json.dumps(reply).encode()
        self.send_response(200)
        for name, value in headers.items():
            self.send_header(name, value)
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    do_GET = do_POST = handle_request

    def log_message(self, *args):
        pass

    @classmethod
    def wait(cls, suffix, match=lambda body: True, timeout=20):
        deadline = time.time() + timeout
        with cls.lock:
            while True:
                for path, headers, body in cls.requests:
                    if path.endswith(suffix) and match(body):
                        return headers, body
                if not cls.lock.wait(deadline - time.time()) and time.time() >= deadline:
                    raise AssertionError('no matching request to {}'.format(suffix))


class ThreadingServer(HTTPServer):
    daemon_threads = True

    def process_request(self, request, address):
        threading.Thread(target=self.process_request_thread, args=(request, address), daemon=True).start()

    def process_request_thread(self, request, address):
        try:
            self.finish_request(request, address)
        finally:
            self.shutdown_request(request)


def sh(command):
    return subprocess.check_output(['/bin/bash', '-c', command]).decode()


def read(path):
    with open(path) as f:
        return f.read()


def meminfo(name):
    return int(re.search(name + r': *(\d+) kB', read('/proc/meminfo')).group(1))


def mode(path):
    return os.stat(path).st_mode & 0o777


def groups():
    return [d for d, _, _ in os.walk(CGROUPS) if 'nmgroup_' in d]


DOCKER = shutil.which('dockerd') is not None
IMAGE = 'ubuntu:24.04'


class AgentTest(unittest.TestCase):
    next_id = 0

    @classmethod
    def setUpClass(cls):
        if os.path.exists(CGROUPS + '/cgroup.controllers'):
            # Like SystemdPost.sh: a group with processes in it cannot have limited children.
            sh('mkdir -p {0}/init; for p in $(cat {0}/cgroup.procs); do echo $p > {0}/init/cgroup.procs; done 2>/dev/null; '
               'echo "+cpu +cpuset +memory" > {0}/cgroup.subtree_control'.format(CGROUPS))
        if DOCKER:
            cls.dockerd = subprocess.Popen(['dockerd', '--storage-driver=vfs'], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            sh('for i in {{1..100}}; do docker info && break; sleep 0.2; done; docker pull -q {}'.format(IMAGE))
        shutil.rmtree(ROOT, ignore_errors=True)
        os.makedirs(ROOT + '/certs')
        sh('cp {}/nodemanager* {}/ && rm {}/nodemanager.json.sample'.format(AGENT, ROOT, ROOT))
        sh('cd {}/certs && openssl req -x509 -newkey rsa:2048 -nodes -subj "/CN=HPC Pack Communication" -days 2 '
           '-keyout nodemanager.key -out nodemanager.crt 2>&1'.format(ROOT))

        head = ThreadingServer(('127.0.0.1', 0), HeadNode)
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.options |= ssl.OP_NO_TLSv1 | ssl.OP_NO_TLSv1_1
        context.load_cert_chain(ROOT + '/certs/nodemanager.crt', ROOT + '/certs/nodemanager.key')
        head.socket = context.wrap_socket(head.socket, server_side=True)
        cls.head = 'https://127.0.0.1:{}'.format(head.server_port)
        cls.callback = 'https://{{0}}:{}/api/{}/'.format(head.server_port, NODE)
        threading.Thread(target=head.serve_forever, daemon=True).start()

        config = {
            'NamingServiceUri': [cls.head + '/resolve/'],
            'DefaultServiceName': 'S', 'UdpMetricServiceName': 'M',
            'HeartbeatUri': cls.callback + 'old', 'RegisterUri': cls.callback + 'registerrequested',
            'MetricInstanceIdsUri': cls.callback + 'getinstanceids', 'HostsFileUri': cls.callback + 'hostsfile',
            'MetricUri': '', 'ListeningUri': 'https://0.0.0.0:40002', 'LogLevel': 1,
            'CertificateChainFile': ROOT + '/certs/nodemanager.crt', 'PrivateKeyFile': ROOT + '/certs/nodemanager.key',
            'AzureInstanceMetaDataUri': cls.head + '/metadata', 'ClusterAuthenticationKey': KEY,
        }
        # The second one is what the documentation used to recommend.
        for name in ('/nodemanager.json', '/nodemanager_backup.json'):
            with open(ROOT + name, 'w') as f:
                json.dump(config, f)
            os.chmod(ROOT + name, 0o644)
        cls.agent = subprocess.Popen([ROOT + '/nodemanager'], cwd=ROOT, stdout=subprocess.DEVNULL)
        for _ in range(100):
            try:
                socket.create_connection(('127.0.0.1', 40002)).close()
                break
            except OSError:
                time.sleep(0.1)

    @classmethod
    def tearDownClass(cls):
        cls.agent.kill()
        cls.agent.wait()
        if DOCKER:
            cls.dockerd.terminate()
            cls.dockerd.wait()

    def call(self, operation, body=None, callback='', key=KEY):
        request = urllib.request.Request(
            'https://127.0.0.1:40002/api/{}/{}'.format(NODE, operation), json.dumps(body).encode(),
            {'AuthenticationKey': key, 'CallbackUri': callback, 'Content-Type': 'application/json'})
        with urllib.request.urlopen(request, context=ssl._create_unverified_context(), timeout=60) as response:
            return json.loads(response.read().decode())

    def start(self, command, env=None, user='CORP\\alice', keys=(None, None), task=None, **info):
        AgentTest.next_id += 1
        task = task or AgentTest.next_id
        start = {'commandLine': command, 'taskRequeueCount': 0, 'environmentVariables': env or {}}
        start.update(info)
        self.call('startjobandtask', {
            'm_Item1': {'JobId': task, 'TaskId': task}, 'm_Item2': start, 'm_Item3': user, 'm_Item4': 'Pa55-word!',
            'm_Item5': keys[0], 'm_Item6': keys[1]}, self.callback + 'taskcompleted')
        return task

    def result(self, task, timeout=30):
        body = HeadNode.wait('/taskcompleted', lambda b: b['TaskInfo']['TaskId'] == task, timeout)[1]
        self.assertEqual(body['NodeName'], NODE)
        self.assertTrue(body['TaskInfo']['Exited'])
        return body['TaskInfo']

    def run_task(self, command, **kwargs):
        return self.result(self.start(command, **kwargs))

    def wait_for(self, condition, what, timeout=10):
        deadline = time.time() + timeout
        while not condition():
            self.assertLess(time.time(), deadline, 'timed out waiting for ' + what)
            time.sleep(0.05)

    # Protocol

    def test_requires_the_key(self):
        for key in ('', 'wrong', KEY + 'x'):
            with self.assertRaises(urllib.error.HTTPError) as error:
                self.call('ping', key=key)
            self.assertEqual(error.exception.code, 401)

    def test_registers_and_sends_heartbeats(self):
        headers, body = HeadNode.wait('/registerrequested')
        self.assertEqual(headers['AuthenticationKey'], KEY)
        self.assertEqual(body['NodeName'], NODE)
        sockets = set(re.findall(r'(?m)^physical id\s*: (\d+)$', read('/proc/cpuinfo')))
        self.assertEqual((body['CoreCount'], body['SocketCount']), (os.cpu_count(), len(sockets) or 1))
        self.assertEqual(body['MemoryMegabytes'], meminfo('MemTotal') // 1024)
        self.call('ping', callback=self.callback + 'computenodereported')
        body = HeadNode.wait('/computenodereported')[1]
        self.assertEqual(body['Name'], NODE)

    def test_a_new_address_helps_a_stuck_heartbeat(self):
        self.addCleanup(setattr, HeadNode, 'knows_names', True)
        HeadNode.knows_names = False
        # Failing makes the agent forget the names it knows.
        self.call('ping', callback='https://127.0.0.1:1/computenodereported')
        time.sleep(0.5)
        self.call('ping', callback=self.callback + 'stuck/computenodereported')
        time.sleep(0.5)
        self.call('ping', callback=self.head + '/direct/computenodereported')
        HeadNode.wait('/direct/computenodereported', timeout=5)

    def test_configuration_stays_private(self):
        config = ROOT + '/nodemanager.json'
        self.assertEqual((mode(config), mode(ROOT + '/nodemanager_backup.json')), (0o600, 0o600))
        inode = os.stat(config).st_ino
        self.call('ping', callback=self.callback + 'second/computenodereported')
        self.assertNotEqual(os.stat(config).st_ino, inode)
        self.assertEqual(mode(config), 0o600)
        self.assertEqual(json.loads(read(config))['ClusterAuthenticationKey'], KEY)

    def test_updates_the_hosts_file(self):
        self.wait_for(lambda: 'FAKENODE' in read('/etc/hosts'), 'the hosts entry')
        self.assertIn('localhost', read('/etc/hosts'))

    def test_reports_metrics(self):
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
            s.bind(('127.0.0.1', 0))
            s.settimeout(20)
            uri = 'udp://{{0}}:{}/api/{}/metricreported'.format(s.getsockname()[1], NODE_ID)
            time.sleep(1.5)
            self.call('metricconfig', {'MetricCounters': [
                {'Path': path, 'MetricId': 3 + i, 'InstanceId': 1, 'InstanceName': '_Total'} for i, path in enumerate([
                    '\\Memory\\Available MBytes', '\\Unknown', '\\Processor\\% Processor Time',
                    '\\System\\Context switches/sec', '\\Network Interface\\Bytes Total/sec'])]}, uri)
            # Something to measure: an idle machine can use less than one tick per second.
            busy = subprocess.Popen(['/bin/sh', '-c', 'while :; do :; done'])
            self.addCleanup(busy.wait)
            self.addCleanup(busy.kill)
            packet = s.recv(2048)
            while 0 in struct.unpack('<4f', packet[348:364]):
                self.call('ping')
                packet = s.recv(2048)
        self.assertEqual(len(packet), 1024)
        version, first, _, _, _, count, ticks = struct.unpack('<iIHH8sii', packet[:28])
        self.assertEqual((version, first, count, ticks), (1, 0x39355b92, 4, 1))
        self.assertEqual(struct.unpack('<8H', packet[28:44]), (3, 1, 5, 1, 6, 1, 7, 1))
        free, cpu, _, _ = struct.unpack('<4f', packet[348:364])
        self.assertAlmostEqual(free, meminfo('MemFree') / 1024, delta=meminfo('MemTotal') / 1024 / 4)
        self.assertLessEqual(cpu, 100)

    # Running tasks

    def test_runs_as_the_user(self):
        self.assertIn('STDOUT: [][C.UTF-8]\n', self.run_task('echo [$LC_ALL][$LANG]', env={'LANG': 'C.UTF-8'})['Message'])
        self.assertIn('STDOUT: [C.UTF-8]\n', self.run_task('echo [$LC_ALL]', env={'LC_ALL': 'C.UTF-8'})['Message'])
        env = {'PLAIN': 'x', 'ODD.NAME': 'y', 'QUOTED': 'it\'s "$HOME"\nline 2', 'HOME': '/wrong'}
        info = self.run_task('id -un; pwd; echo $HOME; printenv ODD.NAME; echo "$QUOTED"; echo oops >&2', env=env)
        self.assertEqual(info['ExitCode'], 0, info)
        self.assertIn('STDOUT: alice\n/home/alice\n/home/alice\ny\nit\'s "$HOME"\nline 2\n', info['Message'])
        self.assertIn('STDERR: oops', info['Message'])
        self.assertEqual([d for d in os.listdir('/tmp') if d.startswith('nodemanager_task_%d_' % info['TaskId'])], [])

    def test_runs_with_su(self):
        info = self.run_task('id -un; echo $V', env={'CCP_SWITCH_USER': '1', 'V': 'value'})
        self.assertIn('STDOUT: alice\nvalue\n', info['Message'])

    def test_works_when_sudo_requires_a_terminal(self):
        sudoers = read('/etc/sudoers')
        self.addCleanup(sh, 'cp -p /tmp/sudoers /etc/sudoers')
        sh('cp -p /etc/sudoers /tmp/sudoers; echo "Defaults requiretty" >> /etc/sudoers')
        self.assertNotEqual(read('/etc/sudoers'), sudoers)
        self.assertIn('STDOUT: alice\n', self.run_task('id -un')['Message'])

    def test_maps_administrators_to_root(self):
        self.assertIn('STDOUT: root\n', self.run_task('id -un', env={'CCP_ISADMIN': '1'})['Message'])

    def test_reports_exit_codes_and_files(self):
        info = self.run_task('cat; exit 7', workingDirectory='/home/alice', stdin='/etc/hostname', stdout='out.txt')
        self.assertEqual(info['ExitCode'], 7)
        self.assertEqual(read('/home/alice/out.txt'), read('/etc/hostname'))
        self.assertEqual(os.stat('/home/alice/out.txt').st_uid, pwd.getpwnam('alice').pw_uid)
        self.assertEqual(self.run_task('true', workingDirectory='/missing')['ExitCode'], 1)

    def test_rejects_unusual_user_names(self):
        for user in ('#0', '-u', 'a:b'):
            with self.assertRaises(urllib.error.HTTPError) as error:
                self.start('true', user=user)
            self.assertEqual(error.exception.code, 500)

    def test_limits_cores_and_counts_time(self):
        if not os.path.isdir(CGROUPS):
            self.skipTest('no control groups')
        info = self.run_task('nproc; timeout 1 sh -c "while :; do :; done"; true', affinity=[1])
        self.assertIn('STDOUT: 1\n', info['Message'])
        self.assertGreater(info['UserProcessorTime'] + info['KernelProcessorTime'], 300)
        self.assertGreater(info['WorkingSet'], 0)
        self.wait_for(lambda: not groups(), 'control groups to be removed')

    def test_waits_until_control_groups_are_ready(self):
        # Docker's own groups would be in the way.
        if DOCKER or not os.path.isdir(CGROUPS + '/init'):
            self.skipTest('needs cgroup v2 without Docker')
        sh('echo "-cpu -cpuset -memory" > {}/cgroup.subtree_control'.format(CGROUPS))
        agent = subprocess.Popen(['sleep', '60'])
        self.addCleanup(agent.wait)
        self.addCleanup(agent.kill)
        sh('echo {} > {}/cgroup.procs'.format(agent.pid, CGROUPS))
        task = self.start('echo done')
        time.sleep(4)
        sh('echo {} > {}/init/cgroup.procs'.format(agent.pid, CGROUPS))
        self.assertEqual(self.result(task)['ExitCode'], 0)

    def test_streams_output(self):
        task = self.start('for i in 1 2 3; do echo line $i; sleep 0.2; done; echo err >&2', stdout=self.head + '/api/message')
        self.result(task)
        HeadNode.wait('/api/message', lambda b: b['Eof'])
        messages = [(h, b) for p, h, b in HeadNode.requests if p == '/api/message']
        self.assertEqual([b['Order'] for _, b in messages], list(range(len(messages))))
        self.assertEqual(''.join(b['Content'] for _, b in messages), 'line 1\nline 2\nline 3\nerr\n')
        # The address was chosen by the job, which must not learn the key this way.
        self.assertFalse([h for h, _ in messages if 'AuthenticationKey' in h])

    def test_peeks_at_output(self):
        task = self.start('echo visible; sleep 30')
        peek = lambda: self.call('peektaskoutput', {'JobId': task, 'TaskId': task})
        self.wait_for(lambda: 'visible' in peek(), 'output')
        self.call('endjob', {'JobId': task})

    # Ending tasks

    def test_ends_all_processes(self):
        # A daemon that detaches completely, which only control groups can keep track of
        task = self.start('setsid nohup sleep 987 >/dev/null 2>&1 & touch /tmp/started; sleep 987')
        self.wait_for(lambda: os.path.exists('/tmp/started'), 'the task')
        reply = self.call('endtask', {'JobId': task, 'TaskId': task, 'TaskCancelGracePeriod': 0})
        self.assertEqual((reply['ExitCode'], reply['Exited'], reply['ProcessIds']), (171, True, ''))
        self.assertEqual(sh('pgrep -fx "sleep 987" || true'), '')
        self.assertIsNone(self.call('endtask', {'JobId': task, 'TaskId': task, 'TaskCancelGracePeriod': 0}))

    def test_grace_period(self):
        polite = self.start('trap "echo bye; exit 9" INT; touch /tmp/polite; while :; do sleep 0.1; done')
        stubborn = self.start('trap "" INT; touch /tmp/stubborn; while :; do sleep 0.1; done')
        self.wait_for(lambda: os.path.exists('/tmp/polite') and os.path.exists('/tmp/stubborn'), 'the tasks')
        end = lambda task, grace=4: self.call(
            'endtask', {'JobId': task, 'TaskId': task, 'TaskCancelGracePeriod': grace}, self.callback + 'taskcompleted')
        self.assertEqual((end(polite)['ExitCode'], self.result(polite)['ExitCode']), (9, 9))
        begin = time.time()
        self.assertFalse(end(stubborn)['Exited'])
        # Asking again does not give it more time.
        self.assertFalse(end(stubborn, 60)['Exited'])
        self.assertEqual(self.result(stubborn)['ExitCode'], 171)
        self.assertGreater(time.time() - begin, 3.5)

    def test_starts_again_while_the_end_is_being_reported(self):
        requeued = []

        def requeue(body):
            if body['TaskInfo']['ExitCode'] == 5 and not requeued:
                requeued.append(body['TaskInfo']['TaskId'])
                self.start('echo again', task=requeued[0], taskRequeueCount=1)
        HeadNode.on_completion = staticmethod(requeue)
        self.addCleanup(setattr, HeadNode, 'on_completion', staticmethod(lambda body: None))
        task = self.start('exit 5')
        second = lambda b: b['TaskInfo']['TaskId'] == task and b['TaskInfo']['TaskRequeueCount'] == 1
        self.assertIn('again', HeadNode.wait('/taskcompleted', second)[1]['TaskInfo']['Message'])

    def test_keeps_a_result_that_cannot_be_reported(self):
        lost = []

        def lose(body):
            if body['TaskInfo']['ExitCode'] == 6:
                lost.append(body['TaskInfo'])
                return False
        HeadNode.on_completion = staticmethod(lose)
        self.addCleanup(setattr, HeadNode, 'on_completion', staticmethod(lambda body: None))
        self.call('ping', callback=self.callback + 'computenodereported')
        task = self.start('exit 6')
        self.wait_for(lambda: lost, 'the report')
        listed = lambda b: [t for j in b['Jobs'] if j['JobId'] == task for t in j['Tasks']]
        self.assertEqual(listed(HeadNode.wait('/computenodereported', lambda b: b['JustStarted'] and listed(b) == lost)[1]), lost)
        self.assertEqual(self.call('endtask', {'JobId': task, 'TaskId': task, 'TaskCancelGracePeriod': 0}), lost[0])
        count = len(HeadNode.requests)
        gone = lambda b: b in [r[2] for r in HeadNode.requests[count:]] and not listed(b)
        HeadNode.wait('/computenodereported', gone)
        self.assertEqual(len(lost), 1)

    def test_end_job_reports_tasks(self):
        task = self.start('sleep 60')
        time.sleep(0.5)
        reply = self.call('endjob', {'JobId': task})
        self.assertEqual(reply['JobId'], task)
        self.assertEqual([(t['TaskId'], t['ExitCode'], t['Exited']) for t in reply['Tasks']], [(task, 170, True)])

    def test_ssh_keys_live_as_long_as_the_job(self):
        first = self.start('true', user='bob', keys=('private', 'ssh-rsa AAAA bob'))
        self.result(first)
        ssh_dir = '/home/bob/.ssh/'
        self.assertEqual((mode(ssh_dir), mode(ssh_dir + 'id_rsa')), (0o700, 0o600))
        self.assertEqual(read(ssh_dir + 'authorized_keys'), 'ssh-rsa AAAA bob\n')
        second = self.start('true', user='bob', keys=('private', 'ssh-rsa AAAA bob'))
        self.call('endjob', {'JobId': first})
        self.assertTrue(os.path.exists(ssh_dir + 'id_rsa'))
        self.call('endjob', {'JobId': second})
        self.assertFalse(os.path.exists(ssh_dir + 'id_rsa'))
        self.assertEqual(read(ssh_dir + 'authorized_keys'), '')

    def test_never_starts_after_being_ended(self):
        # A session hook does what pam_systemd does, only slower: it moves sudo out of the control group.
        if not os.path.isdir(CGROUPS + '/init'):
            self.skipTest('needs cgroup v2')
        with open('/tmp/hook', 'w') as f:
            f.write('#!/bin/sh\nfor p in $PPID $$; do echo $p > {}/init/cgroup.procs; done\nsleep 0.5\n'.format(CGROUPS))
        os.chmod('/tmp/hook', 0o755)
        sh('cp -p /etc/pam.d/sudo /tmp/pam; echo "session required pam_exec.so /tmp/hook" >> /etc/pam.d/sudo')
        self.addCleanup(sh, 'cp -p /tmp/pam /etc/pam.d/sudo')
        for grace in (None, 0, 5):
            task = self.start('touch /tmp/zombie; sleep 654')
            time.sleep(0.25)
            if grace is not None:
                reply = self.call('endtask', {'JobId': task, 'TaskId': task, 'TaskCancelGracePeriod': grace})
                self.assertEqual((reply['ExitCode'], reply['Exited']), (171, True))
            self.call('endjob', {'JobId': task})
            time.sleep(1.5)
            self.assertFalse(os.path.exists('/tmp/zombie'), grace)
        self.assertEqual(sh('pgrep -fx "sleep 654" || true'), '')
        # Without the interruption, the task is moved back to where it can be tracked.
        task = self.start('cat /proc/self/cgroup; touch /tmp/moved; setsid sleep 654')
        self.wait_for(lambda: os.path.exists('/tmp/moved'), 'the task')
        self.assertIn('nmgroup_', self.call('peektaskoutput', {'JobId': task, 'TaskId': task}))
        self.call('endjob', {'JobId': task})
        self.assertEqual(sh('pgrep -fx "sleep 654" || true'), '')

    # Containers

    @unittest.skipUnless(DOCKER, 'needs Docker')
    def test_docker_task(self):
        env = {'CCP_DOCKER_IMAGE': IMAGE, 'V': 'one', 'W': 'two\nlines', 'CCP_DOCKER_VOLUMES': '/etc/hostname:/a,/etc/hosts:/b'}
        info = self.run_task('id -un; echo "$V $W"; ls /a /b; head -1 /etc/os-release; exit 3', env=env)
        self.assertEqual(info['ExitCode'], 3, info)
        ids = self.run_task('id -u; stat -c %u $CCP_MPI_HOSTFILE', env={'CCP_DOCKER_IMAGE': IMAGE})
        self.assertIn('STDOUT: {0}\n{0}\n'.format(pwd.getpwnam('alice').pw_uid), ids['Message'])
        self.assertIn('STDOUT: alice\none two\nlines\n/a\n/b\nPRETTY_NAME="Ubuntu 24.04', info['Message'])
        self.wait_for(lambda: not sh('docker ps -aq'), 'the container to be removed')
        self.assertEqual(os.listdir('/run/hpcnodemanager'), [])

    @unittest.skipUnless(DOCKER, 'needs Docker')
    def test_ends_while_the_image_is_being_pulled(self):
        # A registry that never answers
        with socket.socket() as registry:
            registry.bind(('127.0.0.1', 0))
            registry.listen(5)
            image = '127.0.0.1:{}/image'.format(registry.getsockname()[1])
            clients = lambda: sh('pgrep -af "^docker run .*/image" || true')
            for command in ('true', ''):
                AgentTest.next_id += 1
                task = AgentTest.next_id
                start = threading.Thread(target=self.start, args=(command, {'CCP_DOCKER_IMAGE': image}), kwargs={'task': task})
                start.start()
                self.wait_for(clients, 'the pull')
                reply = self.call('endtask', {'JobId': task, 'TaskId': task, 'TaskCancelGracePeriod': 0})
                self.assertEqual((reply['ExitCode'], reply['Exited'], reply['PrimaryTask']), (171, True, bool(command)))
                self.assertEqual(clients(), '')
                start.join()

    @unittest.skipUnless(DOCKER, 'needs Docker')
    def test_slow_removal_does_not_delay_the_answer(self):
        wrapper = '/usr/local/sbin/docker'
        self.addCleanup(os.remove, wrapper)
        with open(wrapper, 'w') as f:
            f.write('#!/bin/sh\n[ "$1" != rm ] || sleep 5\nexec /usr/bin/docker "$@"\n')
        os.chmod(wrapper, 0o755)
        for operation in ('endtask', 'endjob'):
            task = self.start('exit 3', env={'CCP_DOCKER_IMAGE': IMAGE})
            self.wait_for(lambda: sh('pgrep -f "[d]ocker rm" || true'), 'the removal', 30)
            begin = time.time()
            reply = self.call(operation, {'JobId': task, 'TaskId': task, 'TaskCancelGracePeriod': 0}, self.callback + 'taskcompleted')
            self.assertLess(time.time() - begin, 3)
            info = reply if operation == 'endtask' else reply['Tasks'][0]
            self.assertEqual((info['ExitCode'], info['Exited']), (3, True))
            self.wait_for(lambda: not sh('docker ps -aq'), 'the container to be removed', 15)
            time.sleep(0.5)
            self.assertFalse([b for p, _, b in HeadNode.requests if p.endswith('/taskcompleted') and b['TaskInfo']['TaskId'] == task])
        task = self.start('trap "exit 3" INT; echo ready; while :; do sleep 0.1; done', env={'CCP_DOCKER_IMAGE': IMAGE})
        ids = {'JobId': task, 'TaskId': task}
        self.wait_for(lambda: 'ready' in self.call('peektaskoutput', ids), 'the task', 30)
        begin = time.time()
        reply = self.call('endtask', dict(ids, TaskCancelGracePeriod=9), self.callback + 'taskcompleted')
        self.assertLess(time.time() - begin, 4)
        # Docker can need more than a second to end the task and to read its output.
        self.assertIn((reply['ExitCode'], reply['Exited']), [(3, True), (171, False)])
        self.assertEqual(self.result(task)['ExitCode'], 3)

    @unittest.skipUnless(DOCKER, 'needs Docker')
    def test_docker_control_files_are_ignored(self):
        bystander = sh('docker run -d {} sleep 600'.format(IMAGE)).strip()
        task = self.start('cd $(dirname $CCP_MPI_HOSTFILE); echo {} > containerId; echo ready; sleep 600'.format(bystander),
                          env={'CCP_DOCKER_IMAGE': IMAGE})
        ids = {'JobId': task, 'TaskId': task}
        self.wait_for(lambda: 'ready' in self.call('peektaskoutput', ids), 'the task', 30)
        reply = self.call('endtask', dict(ids, TaskCancelGracePeriod=0))
        self.assertEqual((reply['ExitCode'], reply['Exited'], reply['ProcessIds']), (171, True, ''))
        self.assertGreater(reply['WorkingSet'], 0)
        self.wait_for(lambda: sh('docker ps -aq --no-trunc').strip() == bystander, 'only the other container to be left')
        sh('docker rm -f ' + bystander)

    @unittest.skipUnless(DOCKER, 'needs Docker')
    def test_secondary_mpi_container(self):
        task = self.start('', env={'CCP_DOCKER_IMAGE': IMAGE, 'CCP_DOCKER_SKIP_SSH_SETUP': '1'})
        self.assertEqual(sh('docker ps --format "{{.Names}}"').strip(), 'hpcTask_%d_MPI' % task)
        reply = self.call('endjob', {'JobId': task})
        self.assertEqual([t['PrimaryTask'] for t in reply['Tasks']], [False])
        self.assertEqual(sh('docker ps -aq'), '')

    @unittest.skipUnless(DOCKER, 'needs Docker')
    def test_failed_mpi_container_is_removed_at_once(self):
        # The image has no SSH server.
        task = self.start('', env={'CCP_DOCKER_IMAGE': IMAGE})
        self.assertEqual(sh('docker ps -aq'), '')
        self.call('endjob', {'JobId': task})

    # Attempts by a job to gain root's privileges

    def test_job_environment_never_reaches_root(self):
        self.run_task('true')
        script = '/home/alice/evil.sh'
        with open(script, 'w') as f:
            f.write('id -u >> /tmp/evil.log\n')
        os.chmod(script, 0o755)
        for switch in ('0', '1'):
            env = {'BASH_ENV': script, 'ENV': script, 'LD_PRELOAD': '/home/alice/evil.so', 'CCP_SWITCH_USER': switch}
            marker = '/tmp/running' + switch
            task = self.start('touch {}; sleep 30'.format(marker), env=env)
            self.wait_for(lambda: os.path.exists(marker), 'the task')
            owners = set()
            for pid in filter(str.isdigit, os.listdir('/proc')):
                try:
                    with open('/proc/{}/environ'.format(pid), 'rb') as f:
                        if b'evil' in f.read():
                            owners.add(pwd.getpwuid(os.stat('/proc/' + pid).st_uid).pw_name)
                except (FileNotFoundError, ProcessLookupError):
                    pass
            self.assertEqual(owners, {'alice'})
            self.call('endjob', {'JobId': task})
        ids = set(read('/tmp/evil.log').split())
        self.assertEqual(ids, {str(pwd.getpwnam('alice').pw_uid)})

    def test_output_of_other_users_is_not_disclosed(self):
        with open('/root/secret', 'w') as f:
            f.write('TOP-SECRET')
        os.chmod('/root/secret', 0o600)
        info = self.run_task('ln -sf /root/secret ~/link; true', stderr='/root/secret')
        self.assertNotIn('TOP-SECRET', info['Message'])
        task = self.start('rm -f ~/o; ln -s /root/secret ~/o; touch /tmp/linked; sleep 30', stdout='/home/alice/o')
        self.wait_for(lambda: os.path.exists('/tmp/linked'), 'the link')
        self.assertNotIn('TOP-SECRET', self.call('peektaskoutput', {'JobId': task, 'TaskId': task}))
        self.call('endjob', {'JobId': task})

    def test_excessive_output_is_cut_off(self):
        self.run_task('echo \'case "$BASH_EXECUTION_STRING" in head*) yes | head -c 3000000;; esac\' > ~/noisy.sh')
        info = self.run_task('true', env={'BASH_ENV': '/home/alice/noisy.sh'})
        self.assertEqual(info['ExitCode'], 0)
        self.assertLess(len(info['Message']), 10000)

    def test_a_home_directory_only_blocks_its_owner(self):
        self.run_task('mkdir -p ~/.ssh; mkfifo ~/.ssh/authorized_keys', user='eve')
        begin = time.time()
        slow = threading.Thread(target=self.start, args=('true',), kwargs={'user': 'eve', 'keys': ('private', 'ssh-rsa AAAA eve')})
        slow.start()
        time.sleep(0.3)
        self.run_task('true')
        slow.join()
        # A blocked home directory is given up after 10 seconds.
        self.assertLess(time.time() - begin, 9)

    def test_ssh_keys_do_not_follow_links(self):
        self.result(self.start('mkdir -p ~/.ssh; ln -s /root/target ~/.ssh/authorized_keys; ln -s /root/new ~/.ssh/id_rsa',
                               user='mallory'))
        with open('/root/target', 'w') as f:
            f.write('untouched')
        keys = ('private', 'ssh-rsa AAAA evil')
        for command in ('rm ~/.ssh/id_rsa', 'true'):
            self.result(self.start(command, user='mallory', keys=keys))
        self.assertEqual(read('/root/target'), 'untouched')
        self.assertFalse(os.path.exists('/root/new'))

    def test_control_files_in_the_task_folder_are_ignored(self):
        outside = tempfile.mkdtemp()
        os.chmod(outside, 0o755)
        for name in ('freezer.state', 'cgroup.kill', 'cgroup.freeze', 'cpu.stat'):
            with open(os.path.join(outside, name), 'w') as f:
                f.write('SENTINEL')
        marker = '/tmp/forged'
        task = self.start(
            'cd $(dirname $CCP_MPI_HOSTFILE); echo CCP_DOCKER_IMAGE=x > environments; echo 1 > disable_cgroup; '
            'echo ../../../..{} > containerId; echo "echo pwned > /root/pwned" > TestMutualTrust.sh; '
            'touch {}; sleep 987'.format(outside, marker))
        self.wait_for(lambda: os.path.exists(marker), 'the task')
        reply = self.call('endtask', {'JobId': task, 'TaskId': task, 'TaskCancelGracePeriod': 0})
        self.assertTrue(reply['Exited'])
        self.assertEqual({read(os.path.join(outside, n)) for n in os.listdir(outside)}, {'SENTINEL'})
        self.assertEqual(sh('pgrep -fx "sleep 987" || true'), '')
        self.assertFalse(os.path.exists('/root/pwned'))


if __name__ == '__main__':
    unittest.main(verbosity=2)
