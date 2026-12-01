"""Collect offline license evidence for the locked Arch release build."""

import csv
import hashlib
import json
from pathlib import Path
import re
import shutil
import subprocess
import sys
import xml.etree.ElementTree as ET


TARGET = "x86_64-unknown-linux-gnu"
NOTICE_NAME = re.compile(r"^(licen[cs]e|copying|copyright|notice|unlicense)(?:$|[._-])", re.I)
NESTED_NOTICES = {
    "freetype-sys": ("freetype2/LICENSE.TXT", "freetype2/docs/FTL.TXT", "freetype2/docs/GPLv2.TXT"),
    "granit-parser": (".licenses/*",),
    "regex-syntax": ("src/unicode_tables/LICENSE-UNICODE",),
    "ring": ("src/polyfill/once_cell/LICENSE-*", "third_party/fiat/LICENSE"),
    "tracing-core": ("src/spin/LICENSE",),
    "wayland-protocols": ("protocols/COPYING",),
    "wayland-protocols-plasma": (
        "plasma-wayland-protocols/COPYING.LIB",
        "plasma-wayland-protocols/LICENSES/LGPL-2.1-or-later.txt",
    ),
}
PROTOCOLS = {
    "wayland-client": "wayland.xml",
    "wayland-protocols": "protocols/**/*.xml",
    "wayland-protocols-plasma": "plasma-wayland-protocols/src/protocols/*.xml",
    "wayland-protocols-wlr": "wlr-protocols/**/*.xml",
}
ASSET_NOTICES = {"gpui-kit-assets": {"LICENSE-LUCIDE"}}
WORKSPACE_NOTICES = {
    ("rust-i18n-macro", "4.2.4"): ("rust-i18n", "4.2.4", "LICENSE"),
    ("rust-i18n-support", "4.2.4"): ("rust-i18n", "4.2.4", "LICENSE"),
}
ACCESSKIT_COMMON_REV = "a55d3e1a18bb9ef0e4bccc9083fb13c3e0ad8969"
ACCESSKIT_PLATFORM_REV = "c88605b96d04431f9c3c792464a0f2f253480e94"
KUBE_REV = "1ee3fa83430941e75615c21474f5ab1a244202cd"
LYON_PATH_REV = "56219c95c658d4f39de7b190d98e57d5773ba241"
LYON_GEOM_REV = "db98d26a1a90076a7a894262dcb51117eef643c8"
HARFRUST_REV = "efdae3142ab76a2f1524d72cff9e3dfdc5afd7ca"
GPUI_KIT_REV = "9765ae2c9a5eccfa13891248a445991e6f6a09d8"
UPSTREAM_PROJECTS = {
    "accesskit": ("AccessKit/accesskit", "MIT OR Apache-2.0", ("AUTHORS", "LICENSE-APACHE", "LICENSE-MIT")),
    "kube-rs": ("kube-rs/kube", "Apache-2.0", ("LICENSE",)),
    "lyon": ("nical/lyon", "MIT OR Apache-2.0", ("LICENSE-MIT", "LICENSE-APACHE")),
    "harfrust": ("harfbuzz/harfrust", "MIT", (
        "LICENSE", "HARFBUZZ-COPYING", "HARFBUZZ-MACHINE-NOTICES", "MS-USE-COPYING", "UNICODE-LICENSE",
    )),
    "gpui-kit": ("longbridge/gpui-kit", "Apache-2.0", ("LICENSE-APACHE",)),
    "gpu-descriptor": ("zakarumych/gpu-descriptor", "MIT OR Apache-2.0", ("COPYING", "LICENSE-MIT", "LICENSE-APACHE")),
    "profiling": ("aclysma/profiling", "MIT OR Apache-2.0", ("LICENSE-MIT", "LICENSE-APACHE")),
    "xim": ("Riey/xim-rs", "MIT", ("LICENSE",)),
    "taffy": ("DioxusLabs/taffy", "MIT", ("LICENSE",)),
    "svg-fmt": ("nical/rust_debug", "MIT/Apache-2.0", ("LICENSE",)),
    "pathfinder": ("servo/pathfinder", "MIT OR Apache-2.0", ("LICENSE-MIT", "LICENSE-APACHE")),
    "spirv": ("gfx-rs/rspirv", "Apache-2.0", ("LICENSE", "SPIRV-HEADERS-NOTICES")),
    "zune-inflate": (None, "MIT OR Apache-2.0 OR Zlib", ("LICENSE-ZLIB", "LIBDEFLATE-COPYING")),
    "wayland-protocols-plasma": ("smithay/wayland-rs", "MIT", ()),
}
UPSTREAM_CRATES = {
    ("accesskit", "0.24.1"): ("accesskit", ACCESSKIT_COMMON_REV, "common",
        "02750928b55d11d2110957ae426010243e5bd4a93e6453e2b0ebde1df1d87994"),
    ("accesskit_atspi_common", "0.19.1"): ("accesskit", ACCESSKIT_PLATFORM_REV, "platforms/atspi-common",
        "d93c0d0a358d30cc288e3f9197c418a366425c645598dce50c6e07498a98f464"),
    ("accesskit_consumer", "0.38.0"): ("accesskit", ACCESSKIT_PLATFORM_REV, "consumer",
        "4b531b28c87e4e0b463da36f5163318163a240611ca92c5f8d96aa74f6ce8646"),
    ("accesskit_unix", "0.22.1"): ("accesskit", ACCESSKIT_PLATFORM_REV, "platforms/unix",
        "33894a911fc1e09276f2dd0caa1e294ac6f4ed302128c6231cee039b615fc628"),
    ("kube", "5.2.0"): ("kube-rs", KUBE_REV, "kube",
        "f17a19eddfb509970985700b09c1d281a676cd829082799536d385b7ec8eafcb"),
    ("kube-client", "5.2.0"): ("kube-rs", KUBE_REV, "kube-client",
        "50eeeb67c128ca3cf96eef518cebf3a3323ef52f99edfcc90db3f8dd6d4f4b97"),
    ("kube-core", "5.2.0"): ("kube-rs", KUBE_REV, "kube-core",
        "56adb0a0f737b13b59755210702efec915dc58d6094a16d9df1ae63af8f7496b"),
    ("lyon", "1.0.19"): ("lyon", LYON_PATH_REV, "crates/lyon",
        "f0c70099d53a8e32cda8739e977576060b7e3852478a6081d27949d2f0013375"),
    ("lyon_algorithms", "1.0.22"): ("lyon", LYON_GEOM_REV, "crates/algorithms",
        "9d1b1e0fc515c1e53a1d604252c6a45f62666ba769c87485b90b22a27ce8ce1d"),
    ("lyon_geom", "1.0.20"): ("lyon", LYON_GEOM_REV, "crates/geom",
        "7312cd6146fe6a06dbbb854078e5899fd0ed543f119727faf658057d65cc89b5"),
    ("lyon_path", "1.0.19"): ("lyon", LYON_PATH_REV, "crates/path",
        "f32c18792650c570d5751f9a7b4748931aafa96b88c08565a9a5c23fa3bd73c5"),
    ("lyon_tessellation", "1.0.23"): ("lyon", LYON_GEOM_REV, "crates/tessellation",
        "ac13277d6599cf98f73f0c5f78ecd783edd7e59ef21e9192e918437ca620fe02"),
    ("harfrust", "0.5.2"): ("harfrust", HARFRUST_REV, "harfrust",
        "bde128bf5c43ce76c58f1a5602f5684b0e68a5fd80d2db769c8a6f57887a3974"),
    ("gpui-kit", "0.6.6"): ("gpui-kit", GPUI_KIT_REV, "crates/kit",
        "5da0858bb76d851382c74716048b3acefe09f61b7ed2c78f69d4b25221e4abc9"),
    ("gpui-kit-assets", "0.6.6"): ("gpui-kit", GPUI_KIT_REV, "crates/assets",
        "0c2c33534fafa122e363e5eb409700fb888d3ecca155b3d22f1fba47773a0d27"),
    ("gpui-component", "0.6.6"): ("gpui-kit", GPUI_KIT_REV, "crates/component",
        "8b5140cfc7820c025a48a97648e73b8d856fec40f32fa3af8290ca27bf089a28"),
    ("gpu-descriptor", "0.3.2"): ("gpu-descriptor", "bb28b4e55b742e0ea3e7a0968e7ee6287ba0e06a", "gpu-descriptor",
        "43f3e446023248f7d6afb05a1d946aa6397bf1100f838efee65bc3242e845049"),
    ("gpu-descriptor-types", "0.2.0"): ("gpu-descriptor", "9f2fb9546591322e7b77ee1e79385e01effd85e4", "types",
        "90d76cb4f71ef264c9c13dccd1d93700fd6a92abab07d7d95095534c4f31af38"),
    ("profiling", "1.0.18"): ("profiling", "8271551172eb6fa4cba47369aedd93790c623df9", "profiling",
        "5c2cc51af406c9e636730400d7fd1293c3cc3ef294421113c6af826bb2d47c1b"),
    ("profiling-procmacros", "1.0.18"): ("profiling", "8271551172eb6fa4cba47369aedd93790c623df9", "profiling-procmacros",
        "5e3aa7f36a75631b8bcb63c9344fd838993700de1f4099666619c2fa18d32aeb"),
    ("xim-ctext", "0.3.0"): ("xim", "65f77e44524ba487285a63aac4080faf2c05b4ed", "xim-ctext",
        "526a494b30d21f725075aa0c15efc3032ed9e17aba1fd7186efdb9c0bd70a86d"),
    ("xim-parser", "0.2.2"): ("xim", "7300de35a111de2df1a694bf70454532a8419685", "xim-parser",
        "c4c6201c8e43d56159e85a9391ee4987fb63e86596e018af54dbbf8a3a3b80ad"),
    ("taffy", "0.13.0"): ("taffy", "45a56299d366ddb383e593a1f0372158d00e8530", "",
        "6667885273cac487dad455074aa4251f963ea348c73f083566babd691126b9da"),
    ("svg_fmt", "0.4.5"): ("svg-fmt", "93f414cd572b5c2781df93dbdc068ed13443d05a", "svg_fmt",
        "1ec9c98196c4e873d78f2e07c0803679266835efb6ecd223f0bc67a4ae39ed29"),
    ("pathfinder_simd", "0.5.7"): ("pathfinder", "c1baff34ca00e0fa77d9f5ca015dbbdc0b5268c0", "simd",
        "730ee58ac022c9273ef0b4c5d9d82f9783c906b017dbab8ddede86e70fb6a6f7"),
    ("spirv", "0.4.0+sdk-1.4.341.0"): ("spirv", "8afc3d0ac8e158128cd1410bb2e4b4c26ab11bb4", "spirv",
        "4d19e7aaeba0b0dd52eaa00bb592dfc6015813385fc47badcee396c353cc1d61"),
    ("zune-inflate", "0.2.54"): ("zune-inflate", "69502ce83fdfecdd0beefd677e2abb3781b29d98", "zune-inflate",
        "a7e3d8fd82218e7f9f2172d41a048e4879abc81228589539e1ec750d72811f90"),
    ("wayland-protocols-plasma", "0.3.12"): (
        "wayland-protocols-plasma", "a3d7927d87799b2955bf491b51c7c2a3a82da661", "wayland-protocols-plasma",
        "d6df77f31935d41dc9429e32dc8dc8c8b5f85d9cf62bba8fc92773af82ce9371",
    ),
}
PARTIAL_UPSTREAM_CRATES = {("harfrust", "0.5.2"), ("zune-inflate", "0.2.54")}
UPSTREAM_TEXT_HASHES = {
    "accesskit-AUTHORS": "3bab8c36f6a85657504aaefb37c7ff34e29b8c917290f3d28a1f0920c992e502",
    "accesskit-LICENSE-APACHE": "62c7a1e35f56406896d7aa7ca52d0cc0d272ac022b5d2796e7d6905db8a3636a",
    "accesskit-LICENSE-MIT": "23f18e03dc49df91622fe2a76176497404e46ced8a715d9d2b67a7446571cca3",
    "accesskit-LICENSE.chromium": "845022e0c1db1abb41a6ba4cd3c4b674ec290f3359d9d3c78ae558d4c0ed9308",
    "kube-rs-LICENSE": "ed80bd7cef632e261d2d4e5d4dc96ea900429825fd6076008e7ebffd962466b9",
    "lyon-LICENSE-MIT": "80f275e90d799911ed3830a7f242a2ef5a4ade2092fe0aa07bfb2d2cf2f2b95e",
    "lyon-LICENSE-APACHE": "216486f29671a4262efe32af6d84a75bef398127f8c5f369b5c8305983887a06",
    "harfrust-LICENSE": "3a7c3f0b887abb7c638faf022d29257418458614c6724b120ceeffb279f9c7d2",
    "harfrust-HARFBUZZ-COPYING": "ba8f810f2455c2f08e2d56bb49b72f37fcf68f1f4fade38977cfd7372050ad64",
    "harfrust-HARFBUZZ-MACHINE-NOTICES": "761f73b570365bfdf81182ebdb47d30e1383bc87b6e648e3dd9a0afd3b68aca2",
    "harfrust-MS-USE-COPYING": "c2cfccb812fe482101a8f04597dfc5a9991a6b2748266c47ac91b6a5aae15383",
    "harfrust-UNICODE-LICENSE": "fe5c62b543e287981db198f2acfa0ca732d12591a1024536dc8fd85dacd77104",
    "gpui-kit-LICENSE-APACHE": "d1b0449e5478c574ba4f686c2656df7fe77d66821a61f8b6ed3378a58ed9a811",
    "gpui-kit-SHADCN-LICENSE": "1564074e13439397221ffd522e2e504d56561994a23d371aa5e3ad43e4f5423f",
    "gpui-kit-MACOS-CLASSIC-LICENSE": "2fef5b9f694e1ddcd7b6625717e1185c710c9462053b737283fcef1d2e663176",
    "gpui-kit-FEATHER-LICENSE": "308028e93fcf84972523cdf6e616f73168546b4953895f516d01287f16fe7bee",
    "gpu-descriptor-COPYING": "f72143f7e9d9fb8bd336b139fa22f825a299591c29f2f7338c5566347b137613",
    "gpu-descriptor-LICENSE-MIT": "5226e27d5fbc683db56c52853cdb9d15b69abadb525a60f95c862c2dbd77cdc8",
    "gpu-descriptor-LICENSE-APACHE": "6bec8c944a6d4251be50ac86bb4ca360bcce5aea472505dee2800e160bf1cdbf",
    "profiling-LICENSE-MIT": "c8167fdeeed46d3f244d3f85c5bf998ce889343691c32be2c61a8bc4b5c08333",
    "profiling-LICENSE-APACHE": "10d30a673cd5e9349bdc02aeb48f14b3386d27d0da32df8f0a555d4aa16aa551",
    "xim-LICENSE": "efa1224931b98468f5005f77285457f8d2eab0a77a15941aa10abbab1ae9a74e",
    "taffy-LICENSE": "f97daf1a0124413dccf399a4e6626b4b74acd05282f80b6d64ac82225650b77a",
    "svg-fmt-LICENSE": "7e98bed7f100747aaae7d82ab94fbe6b76fd6b84b09a3aaa413bff8196d0fbb1",
    "pathfinder-LICENSE-MIT": "0621878e61f0d0fda054bcbe02df75192c28bde1ecc8289cbd86aeba2dd72720",
    "pathfinder-LICENSE-APACHE": "a60eea817514531668d7e00765731449fe14d059d3249e0bc93b36de45f759f2",
    "spirv-LICENSE": "cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30",
    "spirv-SPIRV-HEADERS-NOTICES": "d5eaf099f1c392bfad550845e007cd62dec9c10e5df5daa220d4cbdd2ecc9095",
    "zune-inflate-LICENSE-ZLIB": "7fa429541e55b1509909e058f2d21a37467e4958ec713b357f6e0cf9dc4ee352",
    "zune-inflate-LIBDEFLATE-COPYING": "5d246dd2537307b80fed9ba5fdddf5d0fe7a8f023393a071182b9daed56b40fe",
}
UPSTREAM_SOURCE_HASHES = {
    "harfrust": {
        "src/hb/ot_shaper_arabic_table.rs": "6031a7aa3574fe35308da5c6cc2d340eb0efa2e40ca8b7c7567256ab42f14a4e",
        "src/hb/ot_shaper_indic_table.rs": "1a845ee79d80bb29f94ca2c82aead8500151427c04ae56c9f49f0fdb4e19b706",
        "src/hb/ot_shaper_use_table.rs": "12e8af1b55eb262e173f1b1a3259a9d5f60ee7ce0c70b4fc259f77cee4fa393b",
        "src/hb/ot_shaper_vowel_constraints.rs": "2f61a7eef59a9920375f70dae9ac22c300ca23e5019b9c82aaf40f7c274f0a30",
        "src/hb/tag_table.rs": "b815cf83e3ba3cccf347473be530cd589110be43d688672266e7228d4841bfc9",
        "src/hb/ucd_table.rs": "d902523e6ac24a64c1529ac70b997b3a17c221b243b4a944d380f96775fadaa5",
        "src/hb/unicode_emoji_table.rs": "7c492a3778d3d96152950d2ddceff5a0af3eaf536e094aa43506e178b4379907",
        "src/hb/ot_shaper_indic_machine.rs": "aecf093c54dfc607d90600d32451c9a6313a413543cc1b6e4948aff2c71b3df5",
        "src/hb/ot_shaper_khmer_machine.rs": "11fb14c9d263b63a9fb77c6951b0d8e55428d4a552e6c0b509ca2c67485acc10",
        "src/hb/ot_shaper_myanmar_machine.rs": "1bc6d1a6abcf6b5a0a7151aa72be3552c49a85862142fc601bd0f7a1e8e28c73",
        "src/hb/ot_shaper_use_machine.rs": "85e6c18d0a9eb79871ac317a0ff304771db715f18b0663a676213cf83407aa74",
    },
    "wayland-protocols-plasma": {
        "LICENSE.txt": "1cb6f4dee8c649f175736380495f0af0c753c87f22d50931692968bb24bf2161",
        "src/lib.rs": "8086db9f35dcf1f20e0f82e076c7ab396acee173922e5c77b3363ba45f7534be",
        "src/protocol_macro.rs": "a6333d62da8bd793d3d5c4e40b7cdb7a56262873ea5acddf836fc8fc21b155d3",
        "plasma-wayland-protocols/src/protocols/blur.xml": "a8a8aaf9f9284d55960b0ca628469cd7c06646a5d69c5362a03a525f0ea773b7",
        "plasma-wayland-protocols/COPYING.LIB": "a9bdde5616ecdd1e980b44f360600ee8783b1f99b8cc83a2beb163a0a390e861",
        "plasma-wayland-protocols/LICENSES/LGPL-2.1-or-later.txt": "1ccf09bf2f598308df4bed9cd8e9657dc5cd0973d2800318f2e241486e2edf3f",
    },
    "spirv": {
        "autogen_spirv.rs": "2260b34bd7b8a757be33f835ecc7431f7b791c39e9fa30a0acf47c03ae60b436",
    },
    "zune-inflate": {
        "src/crc/crc_tables.rs": "6d6c5063e7c66cdd9c179c4ad302eefeb6dfd45e8ee78b21d7026efefeeb1ec3",
    },
    "gpui-kit-assets": {
        "LICENSE-LUCIDE": "b495047bd93a9b06913511076f504daba17d5bbeb3e0650f3bb53a4220329c57",
    },
    "gpui-component": {
        "LICENSE-APACHE": UPSTREAM_TEXT_HASHES["gpui-kit-LICENSE-APACHE"],
        "src/theme/default-colors.json": "287a67753d98f68f7b36611e478adc26762ed3c5678d0e4bda132c5ea832046f",
        "src/theme/default-theme.json": "624f6ed89c9d22683c90e16c58f0f83944faba0f8984ccebfdd23a784e900c3f",
    },
}


def cargo_tree(edges):
    output = subprocess.check_output(
        ["cargo", "tree", "--frozen", "--target", TARGET, "-p", "lente",
         "-e", edges, "--prefix", "none", "--format", "{p}"],
        text=True,
    )
    return {tuple(line.split()[:2]) for line in output.splitlines()}


def source_dir(package):
    return Path(package["manifest_path"]).parent


def source_commit(package):
    vcs = json.loads((source_dir(package) / ".cargo_vcs_info.json").read_text())
    return vcs["git"]["sha1"]


def install_upstream_notices(package, pin, sources, destination, prefix):
    name = package["name"]
    project, revision, path, manifest_hash = pin
    repository, license_expression, notices = UPSTREAM_PROJECTS[project]
    crate = source_dir(package)
    vcs = json.loads((crate / ".cargo_vcs_info.json").read_text())
    manifest = (crate / "Cargo.toml.orig").read_bytes()
    if project == "gpu-descriptor":
        manifest = manifest.replace(b"\r\n", b"\n")
    cached_pin = (
        vcs["git"]["sha1"], vcs["path_in_vcs"], package["repository"], package["license"],
        hashlib.sha256(manifest).hexdigest(),
    )
    repository_url = f"https://github.com/{repository}" if repository else None
    expected_pin = (revision, path, repository_url, license_expression, manifest_hash)
    if cached_pin != expected_pin or vcs["git"].get("dirty"):
        raise ValueError(f"Upstream license evidence does not match the cached crate {name}")

    if name in {"accesskit", "accesskit_atspi_common", "accesskit_consumer"}:
        notices += ("LICENSE.chromium",)
    if name == "gpui-component":
        notices = ("SHADCN-LICENSE", "MACOS-CLASSIC-LICENSE")
    if name == "gpui-kit-assets":
        notices += ("FEATHER-LICENSE",)
    for path, expected_hash in UPSTREAM_SOURCE_HASHES.get(name, {}).items():
        if hashlib.sha256((crate / path).read_bytes()).hexdigest() != expected_hash:
            raise ValueError(f"Upstream license evidence does not match {name}: {path}")
    (destination / prefix).mkdir(parents=True, exist_ok=True)
    for notice in notices:
        filename = f"{project}-{notice}"
        content = (sources / filename).read_bytes()
        if hashlib.sha256(content).hexdigest() != UPSTREAM_TEXT_HASHES[filename]:
            raise ValueError(f"Upstream license checksum differs for {filename}")
        (destination / prefix / notice).write_bytes(content)
    return [prefix / notice for notice in notices]


def collect(destination, upstream_sources):
    graph = cargo_tree("normal,build")
    normal = cargo_tree("normal")
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--frozen", "--format-version", "1", "--filter-platform", TARGET],
    ))
    packages = {
        (p["name"], f"v{p['version']}"): p for p in metadata["packages"] if p["source"]
    }
    local = {(p["name"], f"v{p['version']}") for p in metadata["packages"] if not p["source"]}
    if graph - local - packages.keys():
        raise ValueError("Cargo tree and metadata disagree on the release graph")
    if sum((p["name"], f"v{p['version']}") in graph and bool(p["source"])
           for p in metadata["packages"]) != len(graph - local):
        raise ValueError("Ambiguous crate name and version in the release graph")

    destination.mkdir(parents=True, exist_ok=True)
    with (destination / "cargo-licenses.tsv").open("w", newline="", encoding="utf-8") as table:
        rows = csv.writer(table, delimiter="\t", lineterminator="\n")
        rows.writerow(("crate", "version", "edges", "cargo-declared-license", "status", "files"))
        for key in sorted(graph - local):
            package = packages[key]
            name, version = package["name"], package["version"]
            source = source_dir(package)
            prefix = Path("crates") / f"{name}-{version}"
            notices = {
                path.relative_to(source) for path in source.iterdir()
                if path.is_file() and NOTICE_NAME.match(path.name)
            }
            if package["license_file"]:
                notices.add(Path(package["license_file"]))
            code_notice = any(path.as_posix() not in ASSET_NOTICES.get(name, ()) for path in notices)
            for pattern in NESTED_NOTICES.get(name, ()):
                matches = list(source.glob(pattern))
                if not matches:
                    raise ValueError(f"No files matched reviewed notice path {name}: {pattern}")
                notices.update(path.relative_to(source) for path in matches)
            installed = []
            for path in sorted(notices):
                upstream = source / path
                if not upstream.resolve().is_relative_to(source.resolve()) or not upstream.stat().st_size:
                    raise ValueError(f"Invalid notice path {name}: {path}")
                installed.append(prefix / path)
                (destination / prefix / path).parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(upstream, destination / prefix / path)

            status = "source-notices-collected" if code_notice else "crate-text-unresolved"
            crate_version = (name, version)
            pin = UPSTREAM_CRATES.get(crate_version)
            if pin:
                installed.extend(install_upstream_notices(package, pin, upstream_sources, destination, prefix))
                status = "pinned-upstream-notices"
                if crate_version in PARTIAL_UPSTREAM_CRATES:
                    status = "pinned-upstream-partial"
            sibling = WORKSPACE_NOTICES.get((name, version))
            if sibling:
                sibling_name, sibling_version, notice = sibling
                sibling_package = packages[(sibling_name, f"v{sibling_version}")]
                if source_commit(package) != source_commit(sibling_package):
                    raise ValueError(f"Workspace license commit differs for {name}")
                installed.append(Path("crates") / f"{sibling_name}-{sibling_version}" / notice)
                status = "same-commit-workspace-notice"

            if name in PROTOCOLS:
                texts = []
                for path in sorted(source.glob(PROTOCOLS[name])):
                    notice = ET.parse(path).find("copyright")
                    if notice is not None:
                        texts.append(f"{path.relative_to(source)}\n{''.join(notice.itertext()).strip()}")
                if texts:
                    path = prefix / "protocol-copyrights.txt"
                    (destination / path).write_text("\n\n".join(texts) + "\n", encoding="utf-8")
                    installed.append(path)

            rows.writerow((name, version, "normal" if key in normal else "build-only",
                           package["license"] or "", status, ";".join(p.as_posix() for p in installed)))

    sysroot = Path(subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip())
    std_notice = sysroot / "share/doc/rust/COPYRIGHT-library.html"
    if std_notice.is_file():
        shutil.copyfile(std_notice, destination / "rust-std-COPYRIGHT.html")
    else:
        print("Rust std notice unavailable in the installed toolchain", file=sys.stderr)

    lock_hash = hashlib.sha256(Path("Cargo.lock").read_bytes()).hexdigest()
    (destination / "cargo-lock.sha256").write_text(f"{lock_hash}  Cargo.lock\n", encoding="utf-8")
    files = sorted(path for path in destination.rglob("*") if path.is_file() and path.name != "SHA256SUMS")
    with (destination / "SHA256SUMS").open("w", encoding="utf-8") as checksums:
        for path in files:
            checksums.write(f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.relative_to(destination)}\n")


if __name__ == "__main__":
    sources = Path(sys.argv[2]) if len(sys.argv) > 2 else Path(__file__).parent / "upstream-licenses"
    collect(Path(sys.argv[1]), sources)
