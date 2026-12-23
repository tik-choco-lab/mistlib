import hashlib
import io
from pathlib import Path
import tempfile
import unittest
from zipfile import ZipFile

from compat_fetch import fetch_baselines


def sha256(data):
    return hashlib.sha256(data).hexdigest()


class FetchBaselinesTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.out = Path(temp.name)
        binary = b"fake native artifact"
        archive = io.BytesIO()
        with ZipFile(archive, "w") as bundle:
            bundle.writestr("libmistlib.so", binary)
            bundle.writestr("README.md", b"test")
        self.files = {"native.zip": archive.getvalue(), "package.tgz": b"package", "wasm.zip": b"wasm"}
        assets = {name: {"name": name, "sha256": sha256(data)} for name, data in self.files.items()}
        self.manifest = {"schema": 1, "repo": "example/mistlib", "slots": {
            "latest-stable": {"tag": "v1.0.0", "assets": {
                "native": {"linux-x86_64": {**assets["native.zip"], "binarySha256": sha256(binary)}},
                "package": assets["package.tgz"], "wasm": assets["wasm.zip"],
            }},
            "previous-minor": {"tag": None, "reason": "no earlier minor releases"},
        }}
        self.binary = binary
        self.requests = []

    def opener(self, request, timeout):
        self.requests.append((request.full_url, request.get_header("Authorization")))
        return io.BytesIO(self.files[request.full_url.rsplit("/", 1)[-1]])

    def run_fetch(self, platform="linux-x86_64"):
        fetch_baselines(self.manifest, self.out, native_platform=platform, opener=self.opener, token="test")

    def test_download_extract_and_reuse_verified_cache(self):
        self.run_fetch()
        self.assertCountEqual(self.requests, [
            (f"https://github.com/example/mistlib/releases/download/v1.0.0/{name}", "Bearer test")
            for name in self.files
        ])
        self.assertEqual((self.out / "v1.0.0/native/libmistlib.so").read_bytes(), self.binary)
        self.requests.clear()
        self.run_fetch()
        self.assertEqual(self.requests, [])

    def test_refuses_invalid_download_without_installing_it(self):
        self.files["package.tgz"] = b"wrong"
        with self.assertRaisesRegex(ValueError, "SHA-256 mismatch.*package.tgz"):
            self.run_fetch()
        self.assertEqual(list((self.out / "v1.0.0").iterdir()), [])

    def test_refuses_bad_cached_asset_without_fetching_it_again(self):
        self.run_fetch()
        (self.out / "v1.0.0/package.tgz").write_bytes(b"wrong")
        self.requests.clear()
        with self.assertRaisesRegex(ValueError, "SHA-256 mismatch.*package.tgz"):
            self.run_fetch()
        self.assertEqual(self.requests, [])

    def test_refuses_modified_extracted_library(self):
        self.run_fetch()
        (self.out / "v1.0.0/native/libmistlib.so").write_bytes(b"wrong")
        with self.assertRaisesRegex(ValueError, "SHA-256 mismatch.*libmistlib.so"):
            self.run_fetch()

    def test_unpinned_platform_downloads_only_wasm_artifacts(self):
        self.run_fetch("darwin-arm64")
        self.assertEqual(len(self.requests), 2)
        self.assertFalse((self.out / "v1.0.0/native").exists())


class FetchSourcesTest(unittest.TestCase):
    commit = "1" * 40

    def archive(self, files, top=None):
        import tarfile
        top = top or f"mistlib-{self.commit}"
        data = io.BytesIO()
        with tarfile.open(fileobj=data, mode="w:gz") as tar:
            for name, body in files.items():
                info = tarfile.TarInfo(f"{top}/{name}")
                info.size = len(body)
                tar.addfile(info, io.BytesIO(body))
        return data.getvalue()

    def manifest(self, tree):
        return {"repo": "tik-choco-lab/mistlib", "slots": {
            "latest-stable": {"tag": "v9.9.9", "commit": self.commit, "sourceTree": tree},
            "previous-minor": {"tag": None, "reason": "no earlier minor"}}}

    def run_fetch(self, payload, tree):
        from compat_fetch import fetch_sources
        urls = []

        class Response(io.BytesIO):
            def __enter__(self): return self
            def __exit__(self, *args): return False

        def opener(request, timeout):
            urls.append(request.full_url)
            return Response(payload)
        out = Path(self.enterContext(tempfile.TemporaryDirectory()))
        fetch_sources(self.manifest(tree), out, opener=opener)
        return out, urls

    def test_accepts_source_whose_git_tree_matches_the_pin(self):
        from compat_fetch import git_tree
        files = {"Cargo.toml": b"[workspace]\n", "mistlib-core/src/lib.rs": b"pub fn f() {}\n"}
        with tempfile.TemporaryDirectory() as temp:
            for name, body in files.items():
                (Path(temp) / name).parent.mkdir(parents=True, exist_ok=True)
                (Path(temp) / name).write_bytes(body)
            tree = git_tree(Path(temp))
        out, urls = self.run_fetch(self.archive(files), tree)
        self.assertEqual(urls, [f"https://codeload.github.com/tik-choco-lab/mistlib/tar.gz/{self.commit}"])
        self.assertEqual((out / "v9.9.9/mistlib-core/src/lib.rs").read_bytes(), files["mistlib-core/src/lib.rs"])

    def test_refuses_source_with_a_different_tree(self):
        with self.assertRaisesRegex(ValueError, "does not match pinned"):
            self.run_fetch(self.archive({"a.txt": b"x"}), "2" * 40)

    def test_refuses_members_outside_the_commit_directory(self):
        with self.assertRaisesRegex(ValueError, "unexpected source archive member"):
            self.run_fetch(self.archive({"a.txt": b"x"}, top="other"), "2" * 40)
