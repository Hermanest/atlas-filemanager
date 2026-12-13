import json
import importlib.util
import io
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
from PIL import Image
import xml.etree.ElementTree as ET
from unittest.mock import patch

SCRIPTS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(SCRIPTS))
import linux_release as release
import linux_repository as repository
local_spec = importlib.util.spec_from_file_location("linux_local_tests", SCRIPTS / "test-linux-local.py")
local_tests = importlib.util.module_from_spec(local_spec)
local_spec.loader.exec_module(local_tests)


class ReleaseMetadataTests(unittest.TestCase):
    def test_versions_cannot_inject_paths_or_shell_commands(self):
        for version in ["0.1.0", "1.12.0", "2.0.0-rc.1"]:
            self.assertEqual(release.validate_version(version), version)
        for version in ["v1.0.0", "01.0.0", "1.0", "1.0.0-01", "1.0.0-..", "../1.0.0", "1.0.0;id", "1.0.0\n"]:
            with self.subTest(version=version), self.assertRaises(ValueError):
                release.validate_version(version)

    def test_notes_require_exact_version_and_keep_section_boundaries(self):
        changelog = "## [Unreleased]\n\n- Future\n\n## [1.0.0] - 2026-01-01\n\n### Fixed\n\n- A & B\n\n## [0.9.0] - 2025-12-01\n\n- Older\n"
        self.assertEqual(release.release_notes(changelog, "1.0.0"), ("2026-01-01", "### Fixed\n\n- A & B"))
        for text in [changelog + "\n## [1.0.0] - 2026-01-01\n- Duplicate", "## [1.0.0]\n- No date", "## [1.0.0] - 2026-99-99\n- Bad date", "## [1.0.0] - 2026-01-01\n"]:
            with self.assertRaises(ValueError):
                release.release_notes(text, "1.0.0")

    def test_appstream_escapes_notes_and_points_to_the_actual_repository(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "CHANGELOG.md").write_text("## [1.0.0-rc.1] - 2026-01-01\n\n- A & <B>\n")
            with patch.object(release, "ROOT", root):
                info = release.metadata("1.0.0-rc.1", "owner/project", root / "output")
            self.assertTrue(info["prerelease"])
            tree = ET.parse(root / "output" / (release.APP_ID + ".metainfo.xml"))
            self.assertEqual(tree.findtext("releases/release/description/ul/li"), "A & <B>")
            self.assertEqual(tree.findtext("url[@type='bugtracker']"), "https://github.com/owner/project/issues")

    def test_checksums_detect_tampered_packages(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory)
            package = output / "atlas.deb"
            package.write_bytes(b"original")
            release.write_checksums(output)
            repository.verify_assets(output)
            package.write_bytes(b"tampered")
            with self.assertRaises(ValueError):
                repository.verify_assets(output)

    @unittest.skipUnless(shutil.which("dpkg-deb"), "requires dpkg-deb")
    def test_apt_transition_retains_the_old_name_and_depends_on_the_new_package(self):
        with tempfile.TemporaryDirectory() as directory:
            pool = Path(directory)
            repository.build_apt_transition(pool)
            package = pool / "atlas_1.0_all.deb"
            control = subprocess.check_output(["dpkg-deb", "--field", package], text=True)
            self.assertIn("Package: atlas\n", control)
            self.assertIn("Version: 1.0\n", control)
            self.assertIn("Depends: atlas-filemanager\n", control)

    def test_private_beta_points_to_its_run_without_claiming_a_public_release(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "CHANGELOG.md").write_text("## [1.0.0-rc.1] - 2026-01-01\n\n- Fix preview\n")
            env = dict(ATLAS_CANDIDATE_URL="https://github.com/owner/repo/actions/runs/123",
                       GITHUB_SHA="a" * 40, ATLAS_EDITION="free")
            with patch.object(release, "ROOT", root), patch.dict(os.environ, env):
                info = release.metadata("1.0.0-rc.1", "owner/repo", root / "output")
            self.assertEqual(info["distribution"], "beta-test")
            self.assertEqual(info["edition"], "free")
            self.assertEqual(info["revision"], "a" * 40)
            tree = ET.parse(root / "output" / (release.APP_ID + ".metainfo.xml"))
            self.assertEqual(tree.findtext("releases/release/url"), env["ATLAS_CANDIDATE_URL"])

    def test_stable_repository_rejects_prereleases_before_signing(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "atlas-linux.json").write_text(json.dumps({"version": "1.0.0-rc.1", "prerelease": True}))
            with self.assertRaisesRegex(ValueError, "Prereleases"):
                repository.build(root, root / "output", "https://example.com/atlas", "A" * 40)

    def test_old_artifacts_cannot_silently_enter_a_new_release(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory)
            (output / "old.deb").write_bytes(b"old package")
            with self.assertRaisesRegex(ValueError, "must be empty"):
                release.packages("1.0.0", "owner/repo", output / "binary", output, output, output)

    def test_binaries_without_debug_info_are_packaged_unchanged(self):
        # The repack workflow feeds back binaries an earlier run already split.
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / "main.c"
            source.write_text("int main(void) { return 0; }\n")
            binary = root / "atlas"
            subprocess.run(["cc", "-g", "-o", binary, source], check=True)
            [first] = release.split_debug_info([binary], root / "first")
            [second] = release.split_debug_info([first], root / "second")
            self.assertEqual(second.read_bytes(), first.read_bytes())
            self.assertEqual(list((root / "second" / "debug").iterdir()), [])

    def test_distributable_payload_includes_extensions_and_notices(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            binaries = root / "release"
            binaries.mkdir()
            # A real ELF with DWARF, like the release profile's line tables.
            source = root / "main.c"
            source.write_text("int main(void) { return 0; }\n")
            subprocess.run(["cc", "-g", "-o", binaries / "atlas", source], check=True)
            for name in ("atlas-search-service", "atlas-cloud-extension", "atlas-icon-extension"):
                shutil.copy2(binaries / "atlas", binaries / name)
            output = root / "dist"

            def packaging_tool(*args, **kwargs):
                args = [str(arg) for arg in args]
                if args[0] in ('rsvg-convert', 'objcopy'):
                    subprocess.run(args, check=True)
                elif "--target" in args:
                    Path(args[args.index("--target") + 1]).write_bytes(b"native package")
                else:
                    (output / kwargs["env"]["OUTPUT"]).write_bytes(b"AppImage")

            with patch.object(release, "run", side_effect=packaging_tool):
                release.packages("0.1.5", "owner/repo", binaries / "atlas", output,
                                 root / "tools", root / "data")
            with tarfile.open(output / "atlas-0.1.5-linux-x86_64.tar.gz") as archive:
                for name in ("atlas", "atlas-search-service", "atlas-cloud-extension", "atlas-icon-extension"):
                    member = archive.getmember(f"atlas-0.1.5-linux-x86_64/bin/{name}")
                    self.assertTrue(member.mode & 0o111, name)
                    shipped = root / "shipped"
                    shipped.write_bytes(archive.extractfile(member).read())
                    sections = subprocess.run(["readelf", "-S", "-W", shipped], check=True,
                                              capture_output=True, text=True).stdout
                    self.assertNotIn(".debug_info", sections, name)
                    self.assertIn(".gnu_debuglink", sections, name)
                    debug = root / "data" / "debug" / f"{name}.debug"
                    self.assertIn(".debug_info", subprocess.run(["readelf", "-S", "-W", debug], check=True,
                                                                capture_output=True, text=True).stdout)
                notice = archive.extractfile("atlas-0.1.5-linux-x86_64/share/doc/atlas/THIRD-PARTY-NOTICES.txt")
                self.assertEqual(notice.read(), (release.ROOT / "legal/THIRD-PARTY-NOTICES.txt").read_bytes())
                logo = archive.extractfile("atlas-0.1.5-linux-x86_64/share/icons/hicolor/512x512/apps/atlas.png")
                with Image.open(io.BytesIO(logo.read())) as image:
                    self.assertEqual(image.size, (512, 512))
                    self.assertGreater(image.convert('RGBA').getchannel('A').getextrema()[1], 0,
                                       'The installed logo must contain visible pixels')


class InstallerTests(unittest.TestCase):
    def run_installer(self, os_release, *args, env=None, terminal_input=None):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "os-release"
            path.write_text(os_release)
            installer = SCRIPTS / "install-linux.sh"
            command = ["bash", str(installer), *args]
            if terminal_input is not None:
                pipeline = f"cat {shlex.quote(str(installer))} | {shlex.join(['bash', '-s', '--', *args])}"
                command = ["script", "-qec", pipeline, "/dev/null"]
            return subprocess.run(command, input=terminal_input, timeout=15,
                                  env=dict(os.environ, ATLAS_OS_RELEASE=str(path), **(env or {})),
                                  capture_output=True, text=True)

    def test_linux_package_name_avoids_distro_atlas_collision(self):
        nfpm = (release.ROOT / "packaging/linux/nfpm.yaml").read_text(encoding="utf-8")
        self.assertIn("name: atlas-filemanager", nfpm)
        self.assertIn("atlas < 1.0", nfpm)
        installer = (SCRIPTS / "install-linux.sh").read_text(encoding="utf-8")
        self.assertIn('apt-get install -y "$package"', installer)
        self.assertIn('apt-cache madison', installer)
        self.assertIn("repoquery --repo=atlas-filemanager", installer)
        self.assertIn('zypper --non-interactive install --from atlas-filemanager "$package"', installer)
        self.assertIn('pacman -Syu --needed "atlas/$package"', installer)
        self.assertIn("priority=50", installer)
        self.assertIn("[atlas-filemanager]", installer)
        self.assertNotIn("[atlas]\nname=", installer)

    @unittest.skipIf(os.geteuid() == 0, "privileged commands must go through the sudo mock")
    @unittest.skipUnless(shutil.which("script"), "requires util-linux script")
    def test_piped_arch_installer_reads_pacman_confirmations_from_the_terminal(self):
        with tempfile.TemporaryDirectory() as directory:
            tools = Path(directory)
            mocks = {
                "curl": '#!/bin/bash\nwhile (($#)); do if [[ $1 == -o ]]; then echo public-key > "$2"; exit 0; fi; shift; done\n',
                "gpg": f'#!/bin/bash\necho "fpr:::::::::{"A" * 40}:"\n',
                "pacman-key": "#!/bin/bash\nexit 0\n",
                "sudo": '#!/bin/bash\nif [[ $1 == pacman ]]; then exec "$@"; fi\n',
                "pacman": '''#!/bin/bash
case "$1" in
  -Sl) echo 'atlas atlas-filemanager 0.3.0-1' ;;
  -Sy) [[ -t 0 ]] ;;
  -Syu)
    [[ -t 0 && $2 == --needed && $3 == atlas/atlas-filemanager ]] || exit 1
    read -r replace && read -r proceed && [[ $replace == y && $proceed == s ]]
    ;;
esac
''',
            }
            for name, content in mocks.items():
                (tools / name).write_text(content)
                (tools / name).chmod(0o755)
            result = self.run_installer(
                "ID=arch\n", "--repo-url", "https://example.com/atlas", "--fingerprint", "A" * 40,
                env={"PATH": str(tools) + ":" + os.environ["PATH"]}, terminal_input="y\ns\n",
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn("Atlas installed.", result.stdout)

    @unittest.skipIf(os.geteuid() == 0, "privileged commands must go through the sudo mock")
    def test_dnf_installs_the_build_the_atlas_repository_serves(self):
        # Releases before the rename only publish "atlas"; the distro's own
        # "atlas" must never be installed, and the new name wins once present.
        for served, expected in [("atlas", "atlas-0:0.1.10-1.x86_64"),
                                 ("atlas atlas-filemanager", "atlas-filemanager-0:0.1.10-1.x86_64")]:
            with self.subTest(served=served), tempfile.TemporaryDirectory() as directory:
                tools = Path(directory)
                log = tools / "privileged.log"
                mocks = {
                    "curl": '#!/bin/bash\nwhile (($#)); do if [[ $1 == -o ]]; then echo public-key > "$2"; exit 0; fi; shift; done\n',
                    "gpg": f'#!/bin/bash\necho "fpr:::::::::{"A" * 40}:"\n',
                    "dnf": "#!/bin/bash\nexit 1\n",
                    "sudo": ('#!/bin/bash\necho "$*" >> "$ATLAS_TEST_LOG"\n'
                             'if [[ $* == *repoquery* && " $ATLAS_TEST_SERVED " == *" ${@: -1} "* ]]; then\n'
                             '  echo "${@: -1}-0:0.1.10-1.x86_64"\nfi\n'),
                }
                for name, content in mocks.items():
                    (tools / name).write_text(content)
                    (tools / name).chmod(0o755)
                result = self.run_installer("ID=fedora\n", "--repo-url", "https://example.com/atlas", "--fingerprint", "A" * 40,
                                            env={"PATH": str(tools) + ":" + os.environ["PATH"],
                                                 "ATLAS_TEST_LOG": str(log), "ATLAS_TEST_SERVED": served})
                self.assertEqual(result.returncode, 0, result.stderr)
                commands = log.read_text().splitlines()
                self.assertIn(f"dnf install -y {expected}", commands)
                self.assertFalse([c for c in commands if c in ("dnf install -y atlas", "dnf install -y atlas-filemanager")])

    @unittest.skipIf(os.geteuid() == 0, "privileged commands must go through the sudo mock")
    def test_apt_takes_atlas_from_the_atlas_repository(self):
        # Another source offering "atlas" (newer, or the same version) must not
        # win the candidate, now or on later upgrades.
        for served, expected in [("atlas", "atlas=0.1.10"), ("atlas atlas-filemanager", "atlas-filemanager=0.1.10")]:
            with self.subTest(served=served), tempfile.TemporaryDirectory() as directory:
                tools = Path(directory)
                log = tools / "privileged.log"
                installed = tools / "installed"
                installed.mkdir()
                mocks = {
                    "curl": '#!/bin/bash\nwhile (($#)); do if [[ $1 == -o ]]; then echo public-key > "$2"; exit 0; fi; shift; done\n',
                    "gpg": f'#!/bin/bash\necho "fpr:::::::::{"A" * 40}:"\n',
                    "apt": "#!/bin/bash\nexit 1\n",
                    "apt-cache": ('#!/bin/bash\nname=${@: -1}\n'
                                  'echo " $name | 9.9 | http://archive.ubuntu.com/ubuntu noble/universe amd64 Packages"\n'
                                  'if [[ " $ATLAS_TEST_SERVED " == *" $name "* ]]; then\n'
                                  '  echo " $name | 0.1.10 | https://example.com/atlas/apt stable/main amd64 Packages"\nfi\n'),
                    # Record every privileged command and keep a copy of each installed file.
                    "sudo": ('#!/bin/bash\necho "$*" >> "$ATLAS_TEST_LOG"\n'
                             'if [[ $1 == install ]]; then cp "${@: -2:1}" "$ATLAS_TEST_FILES/$(basename "${@: -1}")" 2>/dev/null || true; fi\n'),
                }
                for name, content in mocks.items():
                    (tools / name).write_text(content)
                    (tools / name).chmod(0o755)
                result = self.run_installer("ID=debian\n", "--repo-url", "https://example.com/atlas", "--fingerprint", "A" * 40,
                                            env={"PATH": str(tools) + ":" + os.environ["PATH"],
                                                 "ATLAS_TEST_LOG": str(log), "ATLAS_TEST_FILES": str(installed),
                                                 "ATLAS_TEST_SERVED": served})
                self.assertEqual(result.returncode, 0, result.stderr)
                commands = log.read_text().splitlines()
                self.assertIn(f"apt-get install -y {expected}", commands)
                self.assertFalse([c for c in commands if "=9.9" in c])
                pin = (installed / "atlas-filemanager.pref").read_text().splitlines()
                self.assertEqual(pin, ["Package: atlas atlas-filemanager", 'Pin: origin "example.com"', "Pin-Priority: 990"])

    def test_distribution_detection_without_mutating_the_system(self):
        for identity, manager in [("ubuntu", "apt"), ("debian", "apt"), ("linuxmint", "apt"), ("fedora", "dnf"), ("opensuse-tumbleweed", "zypper"), ("arch", "pacman"), ("endeavouros", "pacman")]:
            with self.subTest(identity=identity):
                result = self.run_installer(f'ID={identity}\n', "--dry-run")
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn(f"manager: {manager}", result.stdout)
                self.assertIn("No system changes", result.stdout)
        result = self.run_installer('ID=custom\nID_LIKE="ubuntu debian"\n', "--dry-run")
        self.assertIn("manager: apt", result.stdout)
        self.assertNotEqual(self.run_installer("ID=alpine\n", "--dry-run").returncode, 0)

    def test_missing_trust_configuration_fails_before_installation(self):
        result = self.run_installer("ID=debian\n", "--repo-url", "https://example.com/atlas")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("fingerprint", result.stderr)

    def test_mismatched_key_never_invokes_the_package_manager(self):
        with tempfile.TemporaryDirectory() as directory:
            tools = Path(directory)
            marker = tools / "manager-ran"
            mocks = {
                "curl": '#!/bin/bash\nwhile (($#)); do if [[ $1 == -o ]]; then echo public-key > "$2"; exit 0; fi; shift; done\n',
                "gpg": '#!/bin/bash\necho "fpr:::::::::BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB:"\n',
                "apt": f'#!/bin/bash\ntouch "{marker}"\n',
            }
            for name, content in mocks.items():
                (tools / name).write_text(content)
                (tools / name).chmod(0o755)
            result = self.run_installer("ID=debian\n", "--repo-url", "https://example.com/atlas", "--fingerprint", "A" * 40,
                                        env={"PATH": str(tools) + ":" + os.environ["PATH"]})
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("does not match", result.stderr)
            self.assertFalse(marker.exists())


class LocalMatrixTests(unittest.TestCase):
    def test_portable_artifact_tampering_is_rejected_before_any_container_runs(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory)
            (output / "atlas-linux.json").write_text(json.dumps({"version": "0.1.0", "arch": "x86_64"}))
            portable = output / "Atlas.AppImage"
            portable.write_bytes(b"original binary")
            release.write_checksums(output)
            self.assertEqual(local_tests.verify_artifacts(output), "0.1.0")
            portable.write_bytes(b"modified binary")
            with self.assertRaisesRegex(ValueError, "checksum"):
                local_tests.verify_artifacts(output)
            (output / "SHA256SUMS").write_text("")
            with self.assertRaisesRegex(ValueError, "do not cover"):
                local_tests.verify_artifacts(output)

    def test_checksum_paths_cannot_escape_the_artifact_directory(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            output = root / "artifacts"
            output.mkdir()
            outside = root / "outside.bin"
            outside.write_bytes(b"outside")
            (output / "SHA256SUMS").write_text(f"{release.sha256(outside)}  ../outside.bin\n")
            with self.assertRaisesRegex(ValueError, "checksum"):
                local_tests.verify_artifacts(output)


if __name__ == "__main__":
    unittest.main()
