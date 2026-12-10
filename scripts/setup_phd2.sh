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
        cmake -S "$USER_HOME/phd2-src" -B "$USER_HOME/phd2-src/build" -DCMAKE_BUILD_TYPE=Release -DCMAKE_EXE_LINKER_FLAGS="-Wl,--allow-multiple-definition"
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
sudo systemctl disable phd2-headless || true

PHD2_CONFIG="$USER_HOME/.PHDGuidingV2"
if [ ! -f "$PHD2_CONFIG" ]; then
    echo "Writing default PHD2 equipment profile to $PHD2_CONFIG..."
    cat > "$PHD2_CONFIG" << 'EOF'
currentProfile=1
ServerMode=1

[profile/1]
name=AstroPI

[profile/1/camera]
LastMenuChoice=INDI Camera
pixelsize=2.9

[profile/1/scope]
LastMenuChoice=INDI Mount

[profile/1/frame]
focalLength=182

[profile/1/guider/multistar]
enabled=1

[profile/1/indi]
INDIhost=localhost
INDIport=7624
INDIcam=V4L2 CCD
INDIcam_ccd=0
INDIcam_forcevideo=1
INDIcam_forceexposure=0
INDImount=EQMod Mount
EOF
    CURRENT_GROUP=$(id -gn "$CURRENT_USER")
    sudo chown "$CURRENT_USER:$CURRENT_GROUP" "$PHD2_CONFIG"
fi

echo ""
echo "================================================"
echo "  PHD2 headless service installed (on-demand via AstroPI app)!"
echo ""
echo "  Equipment settings (V4L2 camera device, pixel size,"
echo "  guide focal length, and INDI drivers) can now be"
echo "  configured directly from the AstroPI tablet app's"
echo "  Guider tab (no ssh -X needed!)."
echo ""
echo "  Reboot once if video/dialout groups were just added:"
echo "       sudo reboot"
echo "================================================"
