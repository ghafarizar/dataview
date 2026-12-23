"""Prints the licence texts of all libraries, which have to go along with the built program."""

import json
import pathlib
import subprocess

command = ["cargo", "metadata", "--format-version", "1", "--locked"]
packages = json.loads(subprocess.run(command, check=True, stdout=subprocess.PIPE).stdout)["packages"]
names = ("license", "licence", "copying", "notice", "copyright", "unlicense")

# Many libraries share one text, so each text is printed once.
texts = {}
print("Dataview contains the libraries below. Their licence texts follow the list.\n")
for package in sorted(packages, key=lambda package: (package["name"], package["version"])):
    if package["source"] is None:
        continue
    title = f"{package['name']} {package['version']}"
    print(f"{title}: {package['license'] or 'see its text'}, {package['repository'] or 'crates.io'}")
    for path in sorted(pathlib.Path(package["manifest_path"]).parent.iterdir()):
        if path.is_file() and path.name.lower().startswith(names) and path.suffix not in (".rs", ".toml"):
            text = path.read_text(encoding="utf-8", errors="replace").strip()
            texts.setdefault(text, []).append(title)
icons = pathlib.Path(__file__).parent.parent / "assets/icons/LICENSE"
texts.setdefault(icons.read_text(encoding="utf-8").strip(), []).append("Icons")
for text, titles in texts.items():
    print(f"\n{'=' * 80}\n{', '.join(titles)}\n{'=' * 80}\n\n{text}")
