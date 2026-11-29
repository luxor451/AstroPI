#!/bin/bash
# Install INDI camera drivers for AstroPI (ZWO ASI, QHY, ToupTek, SVBONY, Player One, Atik, etc.)
set -e

echo "Updating apt package lists..."
sudo apt-get update

PACKAGES=(
  indi-bin
  indi-asi
  indi-qhy
  indi-toupcam
  indi-svbony
  indi-playerone
  indi-atik
  indi-sbig
  indi-sx
  indi-fli
  indi-gphoto
  indi-altaircam
  indi-omegonprocam
)

for pkg in "${PACKAGES[@]}"; do
  if apt-cache show "$pkg" >/dev/null 2>&1; then
    echo "Installing $pkg..."
    sudo apt-get install -y "$pkg" || echo "Warning: failed to install $pkg"
  else
    echo "Skipping $pkg (not available in configured apt repositories)"
  fi
done

echo "Done! Installed CCD drivers:"
ls /usr/bin/indi_*_ccd 2>/dev/null || true
