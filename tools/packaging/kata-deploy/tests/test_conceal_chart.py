# Copyright (c) 2026 Kata Containers community
# SPDX-License-Identifier: Apache-2.0
"""Run with Python, PyYAML and Helm installed; no cluster is required."""
from pathlib import Path
import json
import subprocess
import tempfile
import unittest

import yaml

CHART = Path(__file__).resolve().parents[1] / 'helm-chart/kata-deploy'


def values(suffix):
    return {
        'deploymentMode': 'job', 'env': {'multiInstallSuffix': suffix},
        'snapshotter': {'setup': ['conceal'], 'conceal': {
            'image': 'quay.io/example/conceal@sha256:' + 'a' * 64,
            'dataDir': '/var/lib/conceal-' + suffix,
            'credentialsDir': '/etc/conceal-' + suffix,
            'kubeletConfigDir': '/var/lib/kubelet',
            'workerURL': 'https://127.0.0.1:35802/prepare',
            'containerdSocket': '/run/containerd/containerd.sock',
            'nativeSnapshotter': 'overlayfs'}},
        'customRuntimes': {'enabled': True, 'runtimes': {
            'worker': {'baseConfig': 'qemu-tdx-runtime-rs',
                       'containerd': {'snapshotter': 'overlayfs'},
                       'runtimeClass': 'apiVersion: node.k8s.io/v1\nkind: RuntimeClass\nmetadata:\n  name: kata-concealer-tdx-' + suffix + '\nhandler: kata-concealer-tdx-' + suffix + '\n'},
            'tenant': {'baseConfig': 'qemu-tdx-runtime-rs',
                       'containerd': {'snapshotter': 'conceal'},
                       'runtimeClass': 'apiVersion: node.k8s.io/v1\nkind: RuntimeClass\nmetadata:\n  name: kata-tenant-' + suffix + '\nhandler: kata-tenant-' + suffix + '\nscheduling:\n  nodeSelector:\n    katacontainers.io/conceal-' + suffix + '-ready: "false"\n'}}},
        'shims': {'qemu-runtime-rs': {'containerd': {'snapshotter': 'conceal'}}},
    }


def render(config):
    with tempfile.NamedTemporaryFile(mode='w', suffix='.yaml') as file:
        yaml.safe_dump(config, file)
        file.flush()
        return subprocess.run(['helm', 'template', 'test', str(CHART), '-f', file.name],
                              capture_output=True, text=True, check=False)


class ConcealChartTests(unittest.TestCase):
    def test_worker_dependency_bootstraps_on_native_runtime(self):
        config = values('a')
        digest = 'a' * 64
        config['concealer'] = {
            'enabled': True,
            'image': 'quay.io/example/concealer-tdx@sha256:' + digest,
            'boot': {name: digest for name in ('kernelSHA256', 'initramfsSHA256', 'firmwareSHA256')},
            'devices': {'plugin': {'image': 'quay.io/example/device-plugin@sha256:' + digest}},
            'tee': {'tdx': {'resourceName': 'tdx.intel.com/keys', 'qgsDirectory': '/var/run/tdx-qgs'}},
            'keyBroker': {'trustee': {'url': 'https://kbs.example', 'keyRepository': 'test', 'caPEM': 'fixture'}},
            'registry': {'authority': 'registry.example', 'policy': {'default': [{'type': 'reject'}]}},
            'tls': {'caPEM': 'fixture'},
            'workerAuthority': {'trustee': {'externalPlugin': 'concealer',
                                           'recoveryKeyURI': 'kbs:///test/worker-identity/recovery',
                                           'signingPublicKeyPEM': 'fixture'}},
            'worker': {'authorization': {'clientCAPEM': 'fixture', 'grants': [{
                'clientSPKISHA256': digest, 'repository': 'registry.example/test',
                'digests': ['sha256:' + digest]}]}},
        }
        result = render(config)
        self.assertEqual(result.returncode, 0, result.stderr)
        objects = [obj for obj in yaml.safe_load_all(result.stdout) if obj]
        worker = next(obj for obj in objects if obj['kind'] == 'DaemonSet'
                      and obj['metadata'].get('labels', {}).get('app.kubernetes.io/name') == 'concealer')
        self.assertEqual(worker['spec']['template']['spec']['runtimeClassName'], 'concealer')
        runtime = next(obj for obj in objects if obj['kind'] == 'RuntimeClass'
                       and obj['metadata']['name'] == 'concealer')
        self.assertEqual(runtime['handler'], 'runc')
        self.assertIn('-stage-node-binary', result.stdout)
        settings = next(obj['data']['settings.json'] for obj in objects
                        if obj['kind'] == 'ConfigMap' and 'settings.json' in obj.get('data', {}))
        self.assertEqual(json.loads(settings)['trusteeAuthority']['externalPlugin'], 'concealer')
        config['concealer']['worker']['maxConcurrentPreparations'] = 1
        result = render(config)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(r'\"layerParallelism\":1', result.stdout)
        config['concealer']['worker']['maxConcurrentPreparations'] = 3
        result = render(config)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(r'\"layerParallelism\":3', result.stdout)
        config['snapshotter']['conceal']['layerParallelism'] = 2
        result = render(config)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(r'\"layerParallelism\":2', result.stdout)
        config['snapshotter']['conceal']['layerParallelism'] = 4
        result = render(config)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('cannot exceed concealer.worker.maxConcurrentPreparations', result.stderr)
        del config['snapshotter']['conceal']['layerParallelism']
        config['snapshotter']['conceal']['workerURL'] = 'https://127.0.0.1:38000/prepare'
        result = render(config)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('must match the Concealer worker port', result.stderr)

    def test_external_worker_layer_parallelism(self):
        config = values('a')
        settings = config['snapshotter']['conceal']
        settings['layerParallelism'] = 3
        result = render(config)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(r'\"layerParallelism\":3', result.stdout)
        settings['layerParallelism'] = 0
        result = render(config)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('layerParallelism must be an integer between 1 and 128', result.stderr)

    def test_scoped_gates_and_ordinary_bootstrap(self):
        for suffix in ('a', 'b'):
            result = render(values(suffix))
            self.assertEqual(result.returncode, 0, result.stderr)
            objects = [obj for obj in yaml.safe_load_all(result.stdout) if obj]
            classes = {obj['metadata']['name']: obj for obj in objects if obj['kind'] == 'RuntimeClass'}
            gate = 'katacontainers.io/conceal-' + suffix + '-ready'
            self.assertEqual(classes['kata-tenant-' + suffix]['scheduling']['nodeSelector'][gate], 'true')
            self.assertNotIn(gate, classes['kata-concealer-tdx-' + suffix]['scheduling']['nodeSelector'])
            builtin = [obj for name, obj in classes.items() if name.startswith('kata-qemu-runtime-rs')]
            self.assertTrue(builtin)
            for obj in builtin:
                self.assertEqual(obj['scheduling']['nodeSelector'][gate], 'true')
            # Per-node Jobs live as YAML inside a ConfigMap.
            templates = [obj for obj in objects if obj['kind'] == 'ConfigMap' and 'job-templates' in obj['metadata']['name']]
            self.assertTrue(templates)
            job_text = yaml.safe_dump(templates)
            self.assertIn('conceal-binary-stage', job_text)
            self.assertIn('/var/lib/kata-conceal-deploy', job_text)
            self.assertNotIn('conceal.io/kvm', result.stdout)

    def test_daemonset_install_rejected(self):
        config = values('a')
        config['deploymentMode'] = 'daemonset'
        result = render(config)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('deploymentMode: job', result.stderr)

    def test_default_chart_has_no_conceal_side_effects(self):
        result = render({})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn('CONCEAL_CONFIG', result.stdout)
        self.assertNotIn('/var/lib/kata-conceal-deploy', result.stdout)


if __name__ == '__main__':
    unittest.main()
