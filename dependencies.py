#!/usr/bin/env python3

# Parse Cargo.toml files for each plugin to collect their external dependencies.
# Meson will lookup those dependencies using pkg-config to be able to link
# static Rust plugins into gst-full.

from argparse import ArgumentParser
from pathlib import Path
import sys


try:
    # Python11 stdlib
    import tomllib
except ImportError:
    import tomli as tomllib


PARSER = ArgumentParser()
PARSER.add_argument('src_dir', type=Path)
PARSER.add_argument('plugins', nargs='*')
PARSER.add_argument('--features', action="store_true", help="Get list of features to activate")
PARSER.add_argument('--gst-version', help="GStreamer version used")
PARSER.add_argument('--feature-deps', action="store_true", help="Get list of feature dependencies per plugin")


# Map plugin name to directory name, for those that does not match.
RENAMES = {
    'rsanalytics': 'analytics',
    'analyticsconverters': 'converters',
    'rsaudiofx': 'audiofx',
    'rsaudioparsers': 'audioparsers',
    'rsfile': 'file',
    'rsflv': 'flavors',
    'rsrtp': 'rtp',
    'rsrtsp': 'rtsp',
    'rsudp': 'udp',
    'rswebp': 'webp',
    'rsonvif': 'onvif',
    'rstracers': 'tracers',
    'rsvalidate': 'validate',
    'rsclosedcaption': 'closedcaption',
    'rswebrtc': 'webrtc',
    'rswebrtcbin2': 'webrtcbin2',
    'rspng': 'png',
    'rsvideofx': 'videofx',
    'rsinter': 'inter',
    'textahead': 'ahead',
    'textwrap': 'wrap',
    'textaccumulate': 'accumulate',
    'imagers': 'image',
    'rsvideoparsers': 'videoparsers',
}

class CargoAnalyzer:
    def __init__(self, src_dir=None):
        self.src_dir = src_dir
        self.plugins = None
        self.features = False
        self.gst_version = "1.18"
        self.feature_deps = False

        self.crates = None

    def load_crates(self):
        with (self.src_dir / 'Cargo.toml').open('rb') as f:
            self.crates = tomllib.load(f)['workspace']['members']

    def get_feature_deps(self):
        res = dict()
        for crate in self.crates:
            crate_path = opts.src_dir / crate / 'Cargo.toml'
            with crate_path.open('rb') as f:
                data = tomllib.load(f)
            if 'lib' not in data or 'dependencies' not in data:
                continue
            name = data['lib']['name']
            deps = set()
            for dep_name, dep_info in data['dependencies'].items():
                if not dep_name.startswith('gst') and 'workspace' in dep_info and dep_info['workspace']:
                    deps.add(dep_name)
            if (len(deps)):
                res[name] = deps
        return res

    def extract_version(self, feature_name):
        if feature_name.startswith('v') and not feature_name == 'vulkan':
            verindex = 1
        elif feature_name.startswith('gst') and len(feature_name) > 3 and feature_name[3].isdigit():
            verindex = 3
        else:
            return None

        parts = feature_name[verindex:].split("_")
        if len(parts) != 2:
            return None
        try:
            return (int(parts[0]), int(parts[1]))
        except ValueError:
            return None

    def extract_features(self, cargo_data):
        features = cargo_data['features']
        print(f'Available features: {features!r}', file=sys.stderr)
        wanted_features = set()
        gst_version_major = int(self.gst_version.split('.')[0])
        gst_version_minor = int(self.gst_version.split('.')[1])
        if gst_version_minor % 2:
            gst_version_minor += 1
        for (name, value) in features.items():
            version = self.extract_version(name)

            if version is None:
                continue
            (majver, minver) = version

            if gst_version_major < majver or gst_version_minor < minver:
                continue
            wanted_features |= set([name])
            wanted_features |= {feature for feature in value if not feature.startswith('dep:')}
            if name.startswith("gst"):
                # Required for some reason for rswebrtc which has a specific feature
                wanted_features |= {f"{cargo_data['package']['name']}/{name}"}

        print(f'Enabling features: {sorted(wanted_features)!r}', file=sys.stderr)
        return wanted_features

    def get_library_names(self, packages):
        """
        Convert package names to library names by parsing Cargo.toml files.
        Returns a set of library name variants (with and without 'lib' prefix)
        for filtering libraries and pkg-config files.
        """
        lib_names = set()

        for package in packages:
            # Find the crate by matching the package name directly
            for crate in self.crates:
                crate_path = self.src_dir / crate / 'Cargo.toml'
                if not crate_path.exists():
                    continue

                # Parse the Cargo.toml to check package name
                with crate_path.open('rb') as f:
                    data = tomllib.load(f)

                # Match against the actual package name in Cargo.toml
                if data.get('package', {}).get('name') == package:
                    if 'lib' in data and 'name' in data['lib']:
                        lib_name = data['lib']['name']
                        # Add library name variants for filtering
                        lib_names.add(f'lib{lib_name}')  # e.g., libgstrsvalidate
                        lib_names.add(lib_name)          # e.g., gstrsvalidate (for .pc files)
                    break

        return lib_names

    def run(self):
        res = set()
        for name in opts.plugins:
            if name.startswith('gst'):
                name = name[3:]

            name = RENAMES.get(name, name)
            crate_path = None
            for crate in self.crates:
                if Path(crate).name == name:
                    crate_path = opts.src_dir / crate / 'Cargo.toml'
            assert crate_path
            with crate_path.open('rb') as f:
                data = tomllib.load(f)
                if opts.features:
                    res |= self.extract_features(data)
                else:
                    try:
                        requires = data['package']['metadata']['capi']['pkg_config']['requires_private']
                    except KeyError:
                        continue
                    res.update([i.strip().replace('>', "|>").replace('<', "|<").replace("==", "|==") for i in requires.split(',')])
        return res

if __name__ == "__main__":
    analyzer = CargoAnalyzer()
    opts = PARSER.parse_args(namespace=analyzer)

    if opts.feature_deps and (opts.features or opts.plugins):
        sys.exit('error: --feature-deps must not be used with --features or plugins')

    analyzer.load_crates()

    if opts.feature_deps:
        for name, deps in analyzer.get_feature_deps().items():
            print('{}: {}'.format(name, ','.join(sorted(deps))))
    else:
        print(','.join(sorted(analyzer.run())))
