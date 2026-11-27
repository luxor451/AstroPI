#!/bin/bash
# =============================================================
#  AstroPI - Headless PHD2 Setup for Radxa Rock 4C+
# =============================================================
set -euo pipefail

CURRENT_USER="${SUDO_USER:-$(whoami)}"
USER_HOME=$(eval echo "~$CURRENT_USER")

echo "================================================"
echo "  AstroPI Headless PHD2 Setup"
echo "================================================"

echo "[1/5] Installing xvfb, v4l-utils, and PHD2..."
sudo apt update
sudo apt install -y xvfb v4l-utils

if ! command -v phd2 >/dev/null 2>&1; then
    if apt-cache show phd2 >/dev/null 2>&1; then
        sudo apt install -y phd2
    else
        echo "  'phd2' apt package not available on this distro; building from source..."
        sudo apt install -y --no-install-recommends \
            build-essential \
            git \
            cmake \
            pkg-config \
            gettext \
            libwxgtk3.2-dev \
            wx-common \
            libindi-dev \
            libnova-dev \
            libcfitsio-dev \
            zlib1g-dev \
            libcurl4-gnutls-dev \
            libusb-1.0-0-dev \
            libudev-dev \
            libv4l-dev \
            libeigen3-dev

        rm -rf "$USER_HOME/phd2-src"
        git clone --depth 1 https://github.com/OpenPHDGuiding/phd2.git "$USER_HOME/phd2-src"
        cmake -S "$USER_HOME/phd2-src" -B "$USER_HOME/phd2-src/build" -DCMAKE_BUILD_TYPE=Release
        JOBS=$(nproc)
        [ "$JOBS" -gt 4 ] && JOBS=4
        cmake --build "$USER_HOME/phd2-src/build" -j"$JOBS"
        sudo cmake --install "$USER_HOME/phd2-src/build"
        sudo ldconfig
    fi
fi

PHD2_BIN=$(command -v phd2)
echo "  PHD2 binary: $PHD2_BIN"

echo "[2/5] Adding $CURRENT_USER to video and dialout groups..."
sudo usermod -aG video,dialout "$CURRENT_USER"

echo "[3/5] Detected V4L2 camera devices:"
v4l2-ctl --list-devices || true
ls -l /dev/v4l/by-id/ 2>/dev/null || ls -l /dev/video* 2>/dev/null || true

echo "[4/5] Installing /etc/systemd/system/phd2-headless.service..."
sudo bash -c "cat > /etc/systemd/system/phd2-headless.service << EOF
[Unit]
Description=PHD2 Headless Guiding Server (Xvfb)
After=network.target astropi.service
Wants=astropi.service

[Service]
Type=simple
User=$CURRENT_USER
ExecStart=/usr/bin/xvfb-run --auto-servernum --server-args=\"-screen 0 1024x768x24\" $PHD2_BIN
Restart=on-failure
RestartSec=5

[Install]
WantedBy=multi-user.target
EOF"

echo "[5/5] Configuring passwordless systemctl restart for astropi..."
TMP_SUDOERS=$(mktemp)
cat > "$TMP_SUDOERS" << EOF
$CURRENT_USER ALL=(root) NOPASSWD: /bin/systemctl restart phd2-headless, /bin/systemctl stop phd2-headless, /bin/systemctl start phd2-headless
EOF
chmod 0440 "$TMP_SUDOERS"
sudo visudo -cf "$TMP_SUDOERS"
sudo install -m 0440 "$TMP_SUDOERS" /etc/sudoers.d/astropi-phd2
rm -f "$TMP_SUDOERS"

sudo systemctl daemon-reload
sudo systemctl enable phd2-headless

echo ""
echo "================================================"
echo "  PHD2 headless service installed & enabled!"
echo ""
echo "  One-time equipment profile setup (required before first start):"
echo "  1. Ensure astropi (indiserver) is running, then run from your PC:"
echo "       ssh -X $CURRENT_USER@192.168.0.100 phd2"
echo "  2. Create a profile in the New Profile Wizard:"
echo "       - Camera: INDI Camera -> Host localhost, Port 7624, Driver 'V4L2 CCD'"
echo "         Select your Microdia /dev/videoX device."
echo "         Pixel size: 2.9 um (IMX290) or 3.75 um (AR0130), Focal length: ~182 mm."
echo "       - Mount:  INDI Mount  -> Host localhost, Port 7624, Driver 'EQMod Mount'"
echo "  3. Enable 'Tools -> Enable Server' in PHD2, then close PHD2."
echo "  4. Reboot (so video/dialout groups take effect):"
echo "       sudo reboot"
echo "================================================"
