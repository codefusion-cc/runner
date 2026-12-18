# The root filesystem every job's virtual machine starts from: GitHub's Actions runner image plus what the CodeFusion
# workflows use, so a job does not install it each time. Packed and published by .github/workflows/image.yml.
#
# Not pinned on purpose: scale sets switch the Actions runner's self-update off, and GitHub refuses a version 30 days
# after the next release, so the weekly rebuild must pick up each new release by itself.
#
# One file for both architectures a host runs (arm64 and amd64): Docker's builder sets TARGETARCH to the platform it
# builds, and each download below is pinned for each.
FROM ghcr.io/actions/actions-runner:latest

ARG TARGETARCH
ARG NODE_VERSION=24.24.0
ARG NODE_SHA256_arm64=1d72b6c0f94bed300f455af7a57c373b1b899cf6768c51176b336a200db5de31
ARG NODE_SHA256_amd64=e18f625c59096773a08eabc889e41a9b44a265478ca3ad36441b66f8216dde17
# pnpm standalone release matching codefusion's packageManager, so jobs whose packageManager names the same version
# skip pnpm/action-setup's download; any other version falls back to installing its own.
ARG PNPM_VERSION=12.14.0
ARG PNPM_SHA256_arm64=cfc780b9e690549e6633e1045fb1fb6ef84e390711e2099e6ccbae91c32456ea
ARG PNPM_SHA256_amd64=3910c3852136bed5bc1511b9137a45fd4357ed6b3970d9d08893641e9005867e
# Only for the system libraries browsers need; each repository still installs its own Playwright and browsers. Kept
# at the version codefusion uses: a job whose browsers load a library this image lacks runs apt for it, which a slow
# archive.ubuntu.com once stretched past the job's step.
ARG PLAYWRIGHT_VERSION=1.65.0
# Docker Compose for `cf-docker` jobs; the Actions runner image has the engine, the CLI and buildx already.
ARG COMPOSE_VERSION=5.6.0
ARG COMPOSE_SHA256_arm64=733ec76717ceb59052a9609b9dadfb523b2df8eab57a54212872d10a58078ea2
ARG COMPOSE_SHA256_amd64=40343e21ca777173e69cff5dbafeb37c6f81f3b0d57d9e597f036e95eb63e76a
# Every download tries again: nodejs.org once dropped an HTTP/2 stream 13 minutes in and failed the build. A transfer
# that stalls under 1 kB/s for a minute counts as failed, so it is tried again rather than waited on.
ARG CURL="curl --retry 5 --retry-all-errors --retry-delay 10 --connect-timeout 30 --speed-limit 1024 --speed-time 60"

USER root

# The names each project gives the architecture, and a build for any other ends here.
RUN case "${TARGETARCH}" in \
      arm64) printf 'NODE_ARCH=arm64\nNODE_SHA256=%s\nPNPM_SHA256=%s\nCOMPOSE_ARCH=aarch64\nCOMPOSE_SHA256=%s\n' "${NODE_SHA256_arm64}" "${PNPM_SHA256_arm64}" "${COMPOSE_SHA256_arm64}" ;; \
      amd64) printf 'NODE_ARCH=x64\nNODE_SHA256=%s\nPNPM_SHA256=%s\nCOMPOSE_ARCH=x86_64\nCOMPOSE_SHA256=%s\n' "${NODE_SHA256_amd64}" "${PNPM_SHA256_amd64}" "${COMPOSE_SHA256_amd64}" ;; \
      *) echo "no image is pinned for '${TARGETARCH}'" >&2; exit 1 ;; \
    esac > /tmp/arch.env

# amd64's Ubuntu packages come from Azure's mirror of archive.ubuntu.com, the one GitHub's own runners use, for this
# build and for each job's apt: on 2026-11-23 archive.ubuntu.com sent 6-60 kB/s, and an amd64 build that takes 4
# minutes was cancelled at its 60. arm64's come from ports.ubuntu.com, which Azure doesn't mirror. apt gives up on a
# mirror that stops answering after 20 s and retries each download.
RUN for file in /etc/apt/sources.list /etc/apt/sources.list.d/*.sources /etc/apt/sources.list.d/*.list; do \
      if [ -f "$file" ]; then sed -i -E 's#https?://(archive|security)\.ubuntu\.com/#http://azure.archive.ubuntu.com/#g' "$file"; fi; \
    done \
 && printf 'Acquire::Retries "3";\nAcquire::http::Timeout "20";\nAcquire::https::Timeout "20";\n' > /etc/apt/apt.conf.d/80-retries \
 && if [ "${TARGETARCH}" = amd64 ]; then grep -rqs 'azure.archive.ubuntu.com' /etc/apt/sources.list /etc/apt/sources.list.d/; fi

# Tools workflows call directly, and a compiler for npm packages with native parts.
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      build-essential ca-certificates gnupg lsof procps psmisc xz-utils zip zstd \
 && mkdir -p -m 755 /etc/apt/keyrings \
 && $CURL -fsSL https://cli.github.com/packages/githubcli-archive-keyring.gpg -o /etc/apt/keyrings/githubcli-archive-keyring.gpg \
 && echo "deb [arch=${TARGETARCH} signed-by=/etc/apt/keyrings/githubcli-archive-keyring.gpg] https://cli.github.com/packages stable main" > /etc/apt/sources.list.d/github-cli.list \
 && apt-get update \
 && apt-get install -y --no-install-recommends gh \
 && rm -rf /var/lib/apt/lists/*

# Node 24 in the tool cache, where actions/setup-node finds it for `node-version: 24` without a download, and on
# the PATH for steps that run without setup-node. Each job's tool cache is its own: shared, a job could leave a
# program there for the next one to run.
ENV RUNNER_TOOL_CACHE=/opt/hostedtoolcache AGENT_TOOLSDIRECTORY=/opt/hostedtoolcache
RUN . /tmp/arch.env \
 && node=/opt/hostedtoolcache/node/${NODE_VERSION}/${NODE_ARCH} \
 && $CURL -fsSLo /tmp/node.tar.xz "https://nodejs.org/dist/v${NODE_VERSION}/node-v${NODE_VERSION}-linux-${NODE_ARCH}.tar.xz" \
 && echo "${NODE_SHA256}  /tmp/node.tar.xz" | sha256sum -c - \
 && mkdir -p "$node" \
 && tar -xJf /tmp/node.tar.xz -C "$node" --strip-components=1 --exclude CHANGELOG.md --exclude LICENSE --exclude README.md \
 && touch "$node.complete" \
 && ln -s "$node"/bin/node "$node"/bin/npm "$node"/bin/npx "$node"/bin/corepack /usr/local/bin/ \
 && rm /tmp/node.tar.xz \
 && test "$(node --version)" = "v${NODE_VERSION}"

# pnpm in the tool cache and on the PATH, verified by SHA-256 for each architecture.
RUN . /tmp/arch.env \
 && pnpm=/opt/hostedtoolcache/pnpm/${PNPM_VERSION}/${NODE_ARCH} \
 && $CURL -fsSLo /tmp/pnpm.tar.gz "https://github.com/pnpm/pnpm/releases/download/v${PNPM_VERSION}/pnpm-linux-${NODE_ARCH}.tar.gz" \
 && echo "${PNPM_SHA256}  /tmp/pnpm.tar.gz" | sha256sum -c - \
 && mkdir -p "$pnpm" \
 && tar -xzf /tmp/pnpm.tar.gz -C "$pnpm" --no-same-owner \
 && chmod 755 "$pnpm/pnpm" \
 && touch "$pnpm.complete" \
 && ln -s "$pnpm/pnpm" /usr/local/bin/pnpm \
 && rm /tmp/pnpm.tar.gz \
 && tmp_home=$(mktemp -d) \
 && test "$(HOME="$tmp_home" pnpm --version)" = "${PNPM_VERSION}" \
 && rm -rf "$tmp_home"

# The libraries Chromium, Firefox and WebKit load. A job's browser install checks them with ldd and runs apt only
# for one that is missing (codefusion's .github/actions/playwright-browsers).
RUN npx -y "playwright@${PLAYWRIGHT_VERSION}" install-deps chromium firefox webkit \
 && rm -rf /var/lib/apt/lists/* /root/.npm

# What a `cf-docker` job's daemon needs beside the engine: pasta, which joins the daemon's network to the machine's,
# iptables for the daemon's own rules in that network, and the Compose plugin. The daemon itself runs only in such a
# job, in a sandbox the guest makes (crates/supervisor/src/docker.rs).
RUN . /tmp/arch.env \
 && apt-get update \
 && apt-get install -y --no-install-recommends iptables passt \
 && rm -rf /var/lib/apt/lists/* \
 && $CURL -fsSLo /usr/local/lib/docker/cli-plugins/docker-compose \
      "https://github.com/docker/compose/releases/download/v${COMPOSE_VERSION}/docker-compose-linux-${COMPOSE_ARCH}" \
 && echo "${COMPOSE_SHA256}  /usr/local/lib/docker/cli-plugins/docker-compose" | sha256sum -c - \
 && chmod 755 /usr/local/lib/docker/cli-plugins/docker-compose \
 && dockerd --version && pasta --version | head -1 && iptables --version && docker compose version

# Jobs install tools and browsers here, each into its own machine, as the user `runner` the Actions runner works as.
RUN rm /tmp/arch.env \
 && mkdir -p /home/runner/.npm /home/runner/.cache \
 && chown -R runner:runner /opt/hostedtoolcache /home/runner/.npm /home/runner/.cache

USER runner
