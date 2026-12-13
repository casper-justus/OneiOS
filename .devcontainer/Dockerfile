FROM mcr.microsoft.com/devcontainers/universal:linux

# The Universal image carries no Android SDK at the path the repo's CI setup
# expects, and setup-build.sh needs cmdline-tools to install the pinned NDK.
USER root
RUN mkdir -p /usr/local/lib/android/sdk/cmdline-tools \
    && curl -sSL https://dl.google.com/android/repository/commandlinetools-linux-11076708_latest.zip -o /tmp/cmdline-tools.zip \
    && unzip -q /tmp/cmdline-tools.zip -d /usr/local/lib/android/sdk/cmdline-tools \
    && mv /usr/local/lib/android/sdk/cmdline-tools/cmdline-tools /usr/local/lib/android/sdk/cmdline-tools/latest \
    && rm /tmp/cmdline-tools.zip
ENV ANDROID_SDK_ROOT=/usr/local/lib/android/sdk
ENV ANDROID_HOME=/usr/local/lib/android/sdk
ENV PATH=/usr/local/lib/android/sdk/cmdline-tools/latest/bin:/usr/local/lib/android/sdk/platform-tools:$PATH
USER codespace
