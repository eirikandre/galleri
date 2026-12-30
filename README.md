# Galleri

En rask bildeviser for macOS og Linux: velg en mappe, og se miniatyrbilder av alle bildene i den
og alle undermappene. Leser vanlige bildeformater, HEIC (via systemet) og RAW fra Fujifilm (RAF)
og Nikon (NEF). Miniatyrbildene lagres lokalt, så mapper på nettverksdisker åpnes raskt neste gang.

## Last ned

Ferdige filer ligger under **Releases** (eller under «Artifacts» på en kjøring i **Actions**).

- **Mac:** pakk ut `Galleri-macos.zip` og flytt Galleri til Programmer. Appen er ikke signert med
  en Apple-utviklerkonto, så første gang: høyreklikk på appen og velg **Åpne**.
- **Linux:** pakk ut `Galleri-linux-x86_64.tar.gz` og start `galleri`. HEIC og andre spesielle
  formater trenger ImageMagick (`sudo apt install imagemagick`).

## Lag en ny versjon

Endre `version` i `Cargo.toml`, og send opp en tagg: `git tag v0.2.0 && git push origin v0.2.0`.
GitHub bygger da begge filene og legger dem på en release-side.

## Bygg selv

    cargo build --release

Hurtigtaster: `+` / `−` / `0` for størrelse på miniatyrbilder, piltaster og mellomrom i stor visning,
`Esc` for å lukke.
