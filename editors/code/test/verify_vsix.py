"""Verify the exact VSIX that will be installed and released on a native runner."""

import argparse
import json
from pathlib import Path
import unittest
from xml.etree import ElementTree
from zipfile import ZipFile


class PackagedExtension(unittest.TestCase):
    def setUp(self):
        self.vsix = ZipFile(args.vsix)
        self.addCleanup(self.vsix.close)
        self.package = json.loads(self.vsix.read("extension/package.json"))
        self.exe = "extension/bin/pesto.exe" if args.target == "win32-x64" else "extension/bin/pesto"

    def test_platform_and_identity(self):
        manifest = ElementTree.fromstring(self.vsix.read("extension.vsixmanifest"))
        identity = manifest.find("{*}Metadata/{*}Identity")
        self.assertIsNotNone(identity)
        self.assertEqual(identity.get("TargetPlatform"), args.target)
        for key in ["Publisher", "Version", "Id"]:
            self.assertEqual(identity.get(key), self.package["name" if key == "Id" else key.lower()])

    def test_one_native_binary(self):
        entries = [p for p in self.vsix.namelist() if p.startswith("extension/bin/")]
        self.assertEqual(entries, [self.exe])
        if args.target != "win32-x64":
            self.assertTrue(self.vsix.getinfo(self.exe).external_attr >> 16 & 0o111)

    def test_exact_build_output(self):
        self.assertTrue(
            self.vsix.read(self.exe) == args.binary.read_bytes(),
            "the packaged CLI differs from the release build",
        )

    def test_bundle_and_resources(self):
        self.assertGreater(self.vsix.getinfo("extension/dist/main.js").file_size, 0)
        self.vsix.getinfo("extension/" + self.package["icon"])
        for section, key in [("grammars", "path"), ("languages", "configuration")]:
            for entry in self.package["contributes"][section]:
                if key in entry:
                    self.vsix.getinfo("extension/" + entry[key].removeprefix("./"))
        for guide in self.package["contributes"]["walkthroughs"]:
            for step in guide["steps"]:
                media = step["media"]["markdown"].removeprefix("./")
                self.assertTrue(self.vsix.read("extension/" + media).strip())
        for path in self.vsix.namelist():
            self.assertFalse(path.startswith(("extension/node_modules/", "extension/test/", "extension/scripts/")))
            self.assertFalse(path.endswith((".map", ".vsix")))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target")
    parser.add_argument("binary", type=Path)
    parser.add_argument("vsix", type=Path)
    args = parser.parse_args()
    unittest.main(argv=[__file__])
