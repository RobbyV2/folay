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
folay watch                                          # save edits locally and run automatic triggers
folay service install                                # register folay watch for the current user
folay status
```

Run `folay --help` to see all commands, and run `folay config --origin` to show every setting and where it comes from.
