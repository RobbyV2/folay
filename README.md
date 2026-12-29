# folay

folay (folder/file overlay) places files from other sources into a project, hides them from the project's git, and sends your edits back to where they belong. A source is a git repository, a plain folder, or a command provider, and a project can use several at once, one above the other.

## Install

- **Linux / macOS:** `curl -fsSL https://github.com/RobbyV2/folay/releases/latest/download/install.sh | sh`
- **Windows (PowerShell):** `irm https://github.com/RobbyV2/folay/releases/latest/download/install.ps1 | iex` (or run the `-setup.exe` installer from Releases)
- **Homebrew:** `brew tap-new local/folay && curl -fsSL https://github.com/RobbyV2/folay/releases/latest/download/folay.rb -o "$(brew --repository local/folay)/Formula/folay.rb" && brew install local/folay/folay`
- **Debian / Ubuntu:** download the `.deb` from Releases and run `sudo apt install ./folay_*_amd64.deb`
- **Arch Linux:** download the `.pkg.tar.zst` from Releases and run `sudo pacman -U ./folay-bin-*.pkg.tar.zst`, or build from the release `PKGBUILD`
- **From source:** `cargo install --path .`

## Usage

```sh
cd some-project
folay clone git@host:me/overlays.git --dir "{{ owner }}/{{ project }}"
folay add NOTES.md notes               # make files and folders part of the overlay
folay add --from dvc data/model.bin    # track large files via a provider (dvc built in)
folay push                             # send edits to their layers and providers
folay pull                             # on every machine

folay clone git@company:overlays/some-project.git    # goes beneath yours
folay config 'paths."docs/"' '["some-project"]'      # its docs only, and edits go back to it
folay env --as sh                                    # print resolved [env] without writing to disk
folay get .env                                       # print a file or template without placing it
folay sync                                           # pull and push once without prompts
folay status
```

## Sync across devices

Set the triggers once in your layer. Replace `overlays` with its name from `folay status`.

```sh
folay config layer.overlays.pull '["change"]'
folay config layer.overlays.push '["change"]'
folay push overlays
```

On each device, clone the same layer, review its settings with `folay accept` and run `folay service install .` in the project. One user service watches all registered projects. For a foreground session, run `folay watch .`.

The watcher sends edits after a short pause and checks the remote about once a minute. For a different pace on one device, use `folay config --to local layer.overlays.pull '["15m"]'`. Run `folay sync` for an immediate round. Use `folay rm` to send deletions.

Folay merges independent edits. When edits overlap, `folay status` names the file. Run `folay pull`, resolve the marked lines and run `folay push`.

## Several remotes

A layer can have more than one remote. Folay keeps them equal, and any one of them is enough to go on.

```sh
folay config layer.overlays.remotes.backup.from https://other.example/me/overlays.git
folay push overlays
```

A remote that was down gets what it missed. If two of them have new commits, folay merges them, and `folay status` names what clashes. Each can have its own branch and triggers, be for reading or writing only, or be a fallback. See `folay config --help`.

Run `folay --help` to see all commands, and run `folay config --origin` to show every setting and where it comes from.
