# Axel Symbols

Axel Symbols Regular contains six glyphs from Adwaita Mono Regular (Iosevka
34.8.0) in [Adwaita Fonts 51.0](https://download.gnome.org/sources/adwaita-fonts/51/adwaita-fonts-51.0.tar.xz).
The [upstream SIL Open Font License](OFL-AdwaitaMono.txt) accompanies the subset.
The original copyright, license description and license URL remain in its name table.

Run these commands in a scratch directory with fontTools 4.61.1 and Brotli
1.2.0, then copy the resulting WOFF2 file into this directory.

```sh
curl -fLO https://download.gnome.org/sources/adwaita-fonts/51/adwaita-fonts-51.0.tar.xz
printf '%s\n' 'fa104ae2c1b96580d322f563ffe8b2dfca5296b0eca4971efd2d8011405123d2  adwaita-fonts-51.0.tar.xz' | sha256sum -c -
tar xf adwaita-fonts-51.0.tar.xz
pyftsubset adwaita-fonts-51.0/mono/AdwaitaMono-Regular.ttf \
  --unicodes=U+21BB,U+23F5,U+25A7,U+25B0,U+25B1,U+283F \
  --flavor=woff2 --name-IDs='*' --output-file=subset.woff2

python - <<'PY'
from fontTools.ttLib import TTFont

font = TTFont("subset.woff2", recalcTimestamp=False)
for record in font["name"].names:
    name = record.toUnicode()
    renamed = name.replace("Adwaita Mono", "Axel Symbols").replace(
        "Adwaita-Mono", "AxelSymbols-Regular"
    )
    if renamed != name:
        record.string = renamed
font.save("AxelSymbols-Regular.woff2")
PY
```
