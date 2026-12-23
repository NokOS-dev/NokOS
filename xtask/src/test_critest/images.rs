//! Image references used by the Linux validation suite of cri-tools v1.37.0.
//! Keep the upstream names, including tag aliases and the explicit digest.
//! The runner fetches these immutable manifests; the VM uses the local mirror.

use crate::test_images::Pinned;

pub const KUBERNETES: &[&Pinned] = &[
    &Pinned {
        repository: "e2e-test-images/busybox",
        tag: "1.29-2",
        index: "sha256:c318242786b139d18676b1c09a0ad7f15fc17f8f16a5b2e625cd0dc8c9703daf",
    },
    &Pinned {
        repository: "e2e-test-images/nginx",
        tag: "1.14-2",
        index: "sha256:13616070e3f29de4417eee434a8ef472221c9e51b3d037b5a6b46cef08eb7443",
    },
    &Pinned {
        repository: "e2e-test-images/httpd",
        tag: "2.4.39-4",
        index: "sha256:3fe7acf013d1264ffded116b80a73dc129a449b0fccdb8d21af8279f2233f36e",
    },
    &Pinned {
        repository: "e2e-test-images/nonewprivs",
        tag: "1.3",
        index: "sha256:8ac1264691820febacf3aea5d152cbde6d10685731ec14966a9401c6f47a68ac",
    },
    &Pinned {
        repository: "pause",
        tag: "3.9",
        index: "sha256:7031c1b283388d2c2e09b57badb803c05ebed362dc88d84b480cc47f72a21097",
    },
];

pub const CRI_TOOLS: &[&Pinned] = &[
    &Pinned {
        repository: "k8s-staging-cri-tools/test-image-user-uid",
        tag: "latest",
        index: "sha256:5880f57c5eeda2a509cf900f8585f72003d5dc05d7c0b276fe509e495c38a137",
    },
    &Pinned {
        repository: "k8s-staging-cri-tools/test-image-user-username",
        tag: "latest",
        index: "sha256:763a76667e037c34dfe0dcd152dd0b208df5cdcfacac955c73b554615206a47c",
    },
    &Pinned {
        repository: "k8s-staging-cri-tools/test-image-user-uid-group",
        tag: "latest",
        index: "sha256:43ce170809a52ac559776a17c0397595cd235e63d4331f87e59912a75ba7dd07",
    },
    &Pinned {
        repository: "k8s-staging-cri-tools/test-image-user-username-group",
        tag: "latest",
        index: "sha256:7b34b898a71ae16e09958b2eeae087df4421240549c4447f0e519b57667aae82",
    },
    &Pinned {
        repository: "k8s-staging-cri-tools/test-image-predefined-group",
        tag: "latest",
        index: "sha256:75d988928d7dc08644d24a1821a2287ff77c6851d8bab7cd2a6d0f91da638d80",
    },
    &Pinned {
        repository: "k8s-staging-cri-tools/test-image-latest",
        tag: "latest",
        index: "sha256:565e94ff3ad7df30a4ce3c5688b9b94f95eef9e37a46b0c9fb1b196a5594031b",
    },
    &Pinned {
        repository: "k8s-staging-cri-tools/test-image-tag",
        tag: "test",
        index: "sha256:16b48063725e7bc0d90a61ce0f23d0e6433d67d8960219e5c116d08cc667f2d8",
    },
    &Pinned {
        repository: "k8s-staging-cri-tools/test-image-tag",
        tag: "all",
        index: "sha256:92e52dd653f45ab50c76eb3acf0d6bdb64fb2f1fc301a425c3cdbcd87005b5e8",
    },
    &Pinned {
        repository: "k8s-staging-cri-tools/test-image-digest",
        tag: "sha256:9700f9a2f5bf2c45f2f605a0bd3bce7cf37420ec9d3ed50ac2758413308766bf",
        index: "sha256:9700f9a2f5bf2c45f2f605a0bd3bce7cf37420ec9d3ed50ac2758413308766bf",
    },
    &Pinned {
        repository: "k8s-staging-cri-tools/test-image-1",
        tag: "latest",
        index: "sha256:7e284943df18b79e67c196a5bd90f216c14bd72c6fb9e780e94be461f7af56e0",
    },
    &Pinned {
        repository: "k8s-staging-cri-tools/test-image-2",
        tag: "latest",
        index: "sha256:1e21bf3c9b520a38e5f1a788c97af6fbbc4a4f3804aa9354f265c3fd85489a02",
    },
    &Pinned {
        repository: "k8s-staging-cri-tools/test-image-3",
        tag: "latest",
        index: "sha256:a122dbefb367b32a3bd27b78d19415976d409083c6db60357995c210df8d82eb",
    },
    &Pinned {
        repository: "k8s-staging-cri-tools/test-image-tags",
        tag: "1",
        index: "sha256:8319fb41ec2c120311fdb75f01a48aedc0baa6089c0c3368e4a7e518b69ebb1c",
    },
    &Pinned {
        repository: "k8s-staging-cri-tools/test-image-tags",
        tag: "2",
        index: "sha256:8319fb41ec2c120311fdb75f01a48aedc0baa6089c0c3368e4a7e518b69ebb1c",
    },
    &Pinned {
        repository: "k8s-staging-cri-tools/test-image-tags",
        tag: "3",
        index: "sha256:8319fb41ec2c120311fdb75f01a48aedc0baa6089c0c3368e4a7e518b69ebb1c",
    },
    &Pinned {
        repository: "k8s-staging-cri-tools/hostnet-nginx-amd64",
        tag: "latest",
        index: "sha256:28f9b0228db198b4ae2f8eff7e5adfb1892783d9ada64cff5de84e0a3cc489fc",
    },
];
