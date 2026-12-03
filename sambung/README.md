# Sambung

Sambung adalah fork tidak resmi dari [NectarLink](https://github.com/thtbee/nectarlink).
Bukan rilis resmi NectarLink dan tidak didukung proyek NectarLink. Nama dan
ikonnya dibedakan mengikuti kebijakan merek NectarLink (`TRADEMARKS.md`).

Di HP tetap dipakai app Android NectarLink resmi: protokolnya tidak diubah.

## Bedanya dengan NectarLink

Semua di sisi Mac (lihat `CHANGELOG.md`, bagian 0.1.7):

- mengendalikan Mac dari HP (touchpad, keyboard, presentasi);
- layar Mac tampil di HP, dengan kontrol sentuh;
- musik Mac di Now playing HP, lewat `media-control`;
- Deck.

Fitur-fitur itu ada di branch `feat/macos-remote-input`, tanpa nama Sambung.
Branch `sambung` menambah nama, ikon, dan skrip pengemasan di folder ini.

## Membuat DMG universal

Butuh macOS dengan Xcode Command Line Tools, Rust (`rustup`), dan Qt 6.12
**resmi**. Qt dari Homebrew tidak cocok untuk app yang dibagikan: ia dibangun
untuk versi macOS Mac pembuatnya saja.

```sh
pipx run --spec aqtinstall aqt install-qt mac desktop 6.12.1 clang_64 -m qtshadertools -O ~/Qt
rustup target add x86_64-apple-darwin
bash sambung/buat-dmg-sambung.sh
```

Hasilnya `dist/Sambung-<versi>-macos-universal.dmg`: Apple silicon dan Intel,
untuk macOS minimum yang dituntut Qt (14.4 untuk Qt 6.12.1). Skripnya berhenti
bila ada file yang tidak universal atau menuntut macOS lebih baru.

| Berkas | Guna |
|---|---|
| `buat-dmg-sambung.sh` | build dua arsitektur, gabung, ganti nama dan ikon, kemas |
| `fix_macos_bundle.py` | memastikan app tidak bergantung pada pustaka di luar dirinya |
| `sambung-icon.svg`, `.png` | ikon app |
| `BACA-SAYA.txt.in` | penjelasan untuk penerima, ikut di dalam DMG |

## Lisensi

Sama dengan NectarLink: GPL-3.0-or-later untuk app, MPL-2.0 untuk pustaka inti
(lihat `LICENSE`). Penerima app berhak atas kode sumber ini.
