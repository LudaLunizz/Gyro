# Gyro

A 3D file viewer for Linux, written in Rust (egui on OpenGL). It also draws the icons of 3D files in Files (Nautilus): each file shows a small picture of its model.

<img src="docs/demo.gif" width="800" alt="Gyro turning a SolidCraft drawer tray, with edges and a cut view">

## What it opens

- **Read by Gyro itself:** STL, 3MF, OBJ (with MTL colours), PLY, glTF/GLB (also meshopt-compressed and quantized), OFF, AMF, 3DS, Collada DAE, VRML 2.0 WRL, X3D.
- **Through SolidCraft** (`solidcraft-cli` must be installed): STEP/STP, IGES/IGS, Rhino 3DM, FreeCAD FCStd, USD/USDA/USDC/USDZ and SolidCraft designs (.sc, .scprt, .scasm, .solidcraft). A design with a feature SolidCraft cannot rebuild still opens as far as it gets, with a note in the top bar.
- **Through Blender** (`blender` on PATH): FBX, .blend, Alembic .abc and Draco-compressed glTF.

Colours shown: PLY vertex colours, OBJ/MTL, glTF materials, 3MF colour groups and base materials, VRML/X3D materials and SolidCraft body colours. Everything else is grey.

## Use

    gyro [FILE]                        open a file (or press Open…)
    gyro FOLDER                        show every 3D file in the folder as a tile (the folder view)
    gyro --check FILE...               read files without a window; prints triangles, size, volume and area, exit 1 if one fails
    gyro --thumbnail FILE OUT.png N    write an N×N picture of the model (what Files uses)
    gyro --help, gyro --version        print the usage or the version

Mouse: drag to turn, right- or middle-drag to move, scroll to zoom, double-click to reset the view.

Keys: ← and → open the previous and next 3D file in the same folder (by name; hidden files are skipped). 1, 2 and 3 show the front, right side and top; 0 goes back to the start view. 5 switches to a flat view without perspective (true shapes, good with 1, 2 and 3) and back. G hides and shows the floor grid: squares of 1, 2 or 5 times a power of ten in the file's units, the size shown in the top bar, on the level of the model's lowest point. A hides and shows the X, Y, Z sign in the bottom-left corner, which shows which way the file's axes point (X red, Y green, Z blue). E draws the sharp edges (faces meeting at more than 30°) and the rims of holes as thin dark lines. "Save picture…" in the top bar saves the view as it is on screen to a PNG, by default next to the model with its name. C cuts the model level with the floor, halfway up, so its inside shows in orange; ↑ and ↓ move the cut, and the top bar says its height. The inside is told by which way the faces are wound, so a file wound inside out shows orange on the outside.

Folder view: `gyro FOLDER`, a folder dropped on the window, Open With → Gyro on a folder in Files, or F in the viewer (the open file's folder) shows every 3D file in the folder as a tile with its picture, in the same order as ← and →. Drag a tile to turn its model right there; double-click a tile to open it, and F goes back to the folder and back again. Only the tile being turned reads its model, and the pictures are drawn one at a time, so a folder of big files stays light on memory.

When the open file changes on disk (saved again in SolidCraft, a slicer or Blender), Gyro reads it again and keeps the view.

The top bar shows the volume and surface area. A model with holes says "not closed" and how many open edges it has, as its volume would be wrong. Edges shared by three or more triangles and parts that cut through each other are not checked.

Sizes: STL, CAD and SolidCraft files in mm, 3MF in its own unit, glTF in metres, the others in the file's own numbers.

## Download

Prebuilt for x86_64 Linux with glibc 2.35 or newer (Ubuntu 22.04+, Debian 12+, Fedora 36+). From the [latest release](https://github.com/LudaLunizz/Gyro/releases/latest), download the `gyro-…-x86_64-linux.tar.gz` file and `SHA256SUMS.txt` into one folder, then run in that folder:

    sha256sum -c SHA256SUMS.txt
    tar -xzf gyro-*-x86_64-linux.tar.gz
    cd gyro-*-x86_64-linux
    packaging/install.sh

The archive holds the source, the binary at `target/release/gyro` and `THIRD-PARTY-NOTICES.txt`. Then do the file icon step below.

## Build and install

From source (Rust 1.95 or newer, a C++ compiler):

    git clone https://github.com/LudaLunizz/Gyro
    cd Gyro
    cargo build --release
    packaging/install.sh

`install.sh` puts `gyro` in `~/.local/bin`, adds Gyro to the app grid and to Open With, teaches the system the STEP, OFF, AMF, X3D, 3DM and FCStd file types, and installs the thumbnailer.

GNOME prefers apps in `~/.local/share/applications` when a file type has no default app set, so Gyro becomes the default for those types. Set the defaults you want to keep first, for example `gio mime model/stl io.tangencylabs.solidcraft.desktop`.

File icons need one more step. Files runs thumbnailers in a sandbox that sees only `/usr`, so the binary must also be in `/usr/local/bin`. Run this from the repo (or unpacked archive) folder after every install or rebuild, then restart Files (`nautilus -q`):

    pkexec install -m 755 "$PWD/target/release/gyro" /usr/local/bin/gyro

FBX, .blend and .abc files get no icon, because Blender is not visible in the sandbox. The sandbox also shows only the file itself: OBJ icons have no MTL colours, and a `.gltf` with a separate `.bin` gets no icon.

## Not done yet

- Textures; glTF lines, points and sparse accessors; colours in AMF, 3DS and DAE; slicer filament colours and painted areas in 3MF; VRML 1.0 and Inline.
- Drag and drop works on X11 only (winit has no Wayland drop support).
- On GNOME Wayland the title bar shows no text (the font code winit uses for it is unmaintained); the file name is in Gyro's top bar.

## License

Copyright © 2026 LudaLunizz.

Gyro is licensed under the GNU General Public License v3.0 only (GPL-3.0-only, see [LICENSE](LICENSE)).

Contact: hello@ludalunizz.com.
