# Stage 2 of the macOS guest for jobs that ask for cf-macos-gpu (README.md): what those jobs need, on a clone of
# stage 1's machine (base.pkr.hcl).
packer {
  required_plugins {
    tart = {
      version = "= 1.21.0"
      source  = "github.com/cirruslabs/tart"
    }
  }
}

variable "base" {
  type        = string
  description = "Stage 1's machine (base.pkr.hcl), which this one is cloned from and never changes."
}

variable "vm_name" {
  type = string
}

variable "runner_version" {
  type = string
}

variable "runner_sha256" {
  type = string
}

variable "zstd_version" {
  type = string
}

variable "zstd_sha256" {
  type = string
}

source "tart-cli" "tart" {
  vm_base_name = var.base
  vm_name      = var.vm_name
  cpu_count    = 4
  memory_gb    = 6
  ssh_password = "admin"
  ssh_username = "admin"
  ssh_timeout  = "180s"
}

build {
  sources = ["source.tart-cli.tart"]

  provisioner "shell" {
    inline = [
      "spctl --status | grep -q 'assessments disabled'",
      # The guest never updates itself: a new image is a new build from a reviewed commit.
      "sudo softwareupdate --schedule off",
      "sudo defaults write /Library/Preferences/com.apple.SoftwareUpdate AutomaticCheckEnabled -bool false",
      "sudo defaults write /Library/Preferences/com.apple.SoftwareUpdate AutomaticDownload -bool false",
      "sudo defaults write /Library/Preferences/com.apple.commerce AutoUpdate -bool false",
      # No indexing of a disk that lives for one job.
      "sudo mdutil -a -i off",
    ]
  }

  # git and the compilers a job's tools expect.
  provisioner "shell" {
    inline = [
      "touch /tmp/.com.apple.dt.CommandLineTools.installondemand.in-progress",
      "softwareupdate -l 2>&1 | tee /tmp/updates.txt",
      "CLT=$(grep -B 1 -E 'Command Line Tools' /tmp/updates.txt | awk -F'*' '/^ *\\*/ {print $2}' | sed -e 's/^ *Label: //' -e 's/^ *//' | sort -V | tail -n1)",
      "if [ -z \"$CLT\" ]; then echo 'no Command Line Tools in the update list'; exit 1; fi",
      "echo \"installing $CLT\"",
      "sudo softwareupdate -i \"$CLT\" --verbose",
      "rm -f /tmp/.com.apple.dt.CommandLineTools.installondemand.in-progress /tmp/updates.txt",
      "xcode-select -p",
      "git --version",
    ]
  }

  # zstd, which actions/cache and heimforge's hand-off action need, as on GitHub's Mac runners. Built from its
  # pinned and checked release, since the image has no Homebrew.
  provisioner "shell" {
    inline = [
      "set -e",
      "cd /tmp",
      "curl -fsSL -o zstd.tar.gz https://github.com/facebook/zstd/releases/download/v${var.zstd_version}/zstd-${var.zstd_version}.tar.gz",
      "echo '${var.zstd_sha256}  zstd.tar.gz' | shasum -a 256 -c -",
      "tar -xzf zstd.tar.gz",
      "make -s -j4 -C zstd-${var.zstd_version}/programs zstd-release >/dev/null",
      "sudo install -d -m 755 /usr/local/bin",
      "sudo install -m 755 -o root -g wheel zstd-${var.zstd_version}/programs/zstd /usr/local/bin/zstd",
      "sudo ln -sf zstd /usr/local/bin/unzstd && sudo ln -sf zstd /usr/local/bin/zstdcat",
      "rm -rf /tmp/zstd.tar.gz /tmp/zstd-${var.zstd_version}",
      "/usr/local/bin/zstd --version",
    ]
  }

  # The job's user: a standard one with no sudo but to power off, so a job can't turn off cf-start.sh's network
  # filter. It logs in by itself, which gives the job the window server and the GPU as on GitHub's Mac runners.
  # Its password is random and kept nowhere but the guest's root-only /etc/kcpassword.
  provisioner "shell" {
    inline = [
      "set -e",
      "PW=$(openssl rand -base64 32 | tr -dc A-Za-z0-9 | head -c 24)",
      "sudo sysadminctl -addUser runner -fullName Runner -password \"$PW\" -home /Users/runner 2>&1 | grep -v -i -e password -e '^.*-----' || true",
      "id runner",
      "sudo createhomedir -c -u runner >/dev/null",
      "if dseditgroup -o checkmember -m runner admin | grep -q '^yes'; then echo 'runner is an admin'; exit 1; fi",
      # kcpassword: the password and a NUL, padded to a multiple of 12, XORed with Apple's fixed key.
      "perl -e '@k=(0x7D,0x89,0x52,0x23,0xD2,0xBC,0xDD,0xEA,0xA3,0xB9,0x1F); $p=shift.chr(0); $p.=chr(0) while length($p)%12; print join(\"\",map{chr(ord(substr($p,$_,1))^$k[$_%11])}0..length($p)-1)' \"$PW\" | sudo tee /etc/kcpassword >/dev/null",
      "sudo chmod 600 /etc/kcpassword && sudo chown root:wheel /etc/kcpassword",
      "sudo defaults write /Library/Preferences/com.apple.loginwindow autoLoginUser runner",
      "sudo -u runner defaults -currentHost write com.apple.screensaver idleTime 0",
      # No App Nap: a windowless browser in the job must not have its timers and frames throttled.
      "sudo -u runner -H defaults write NSGlobalDomain NSAppSleepDisabled -bool YES",
      "sudo -u runner -H defaults read NSGlobalDomain NSAppSleepDisabled | grep -qx 1",
      "echo 'runner ALL=(root) NOPASSWD: /sbin/shutdown -h now' > /tmp/runner-shutdown",
      "sudo install -m 0440 -o root -g wheel /tmp/runner-shutdown /etc/sudoers.d/runner-shutdown && rm /tmp/runner-shutdown",
      # Stage 1 left its own file 0644, which sudo takes but visudo -c refuses; it is removed at the end.
      "sudo chmod 0440 /etc/sudoers.d/admin-nopasswd",
      "sudo visudo -c",
    ]
  }

  # GitHub's Actions runner, pinned and checked, in the job's user's home.
  provisioner "shell" {
    inline = [
      "set -e",
      "cd /tmp",
      "curl -fsSL -o runner.tar.gz https://github.com/actions/runner/releases/download/v${var.runner_version}/actions-runner-osx-arm64-${var.runner_version}.tar.gz",
      "echo '${var.runner_sha256}  runner.tar.gz' | shasum -a 256 -c -",
      "sudo -u runner -H mkdir -p /Users/runner/actions-runner",
      "sudo -u runner -H tar -xzf /tmp/runner.tar.gz -C /Users/runner/actions-runner",
      "rm /tmp/runner.tar.gz",
      "sudo -u runner -H /Users/runner/actions-runner/bin/Runner.Listener --version",
    ]
  }

  # What the build's machine shows as its display, for the log only: Tart's machine is not the Runner's, which
  # gives the job the GPU. A job proves it with spectator/scripts/what-draws.mjs --gpu.
  provisioner "shell" {
    inline = ["system_profiler SPDisplaysDataType || true"]
  }

  provisioner "shell" {
    inline = ["mkdir -p /tmp/cf-files"]
  }

  provisioner "file" {
    source      = "files/"
    destination = "/tmp/cf-files"
  }

  # Neither starts before the next boot, which is a job's: cf-start.sh as root, cf-job.sh in runner's session.
  provisioner "shell" {
    inline = [
      "set -e",
      "sudo install -d -m 755 /usr/local/libexec",
      "sudo install -m 755 -o root -g wheel /tmp/cf-files/cf-start.sh /tmp/cf-files/cf-job.sh /usr/local/libexec/",
      "sudo install -m 644 -o root -g wheel /tmp/cf-files/cc.codefusion.start.plist /Library/LaunchDaemons/",
      "sudo install -m 644 -o root -g wheel /tmp/cf-files/cc.codefusion.job.plist /Library/LaunchAgents/",
      "plutil -lint /Library/LaunchDaemons/cc.codefusion.start.plist /Library/LaunchAgents/cc.codefusion.job.plist",
      "rm -rf /tmp/cf-files",
    ]
  }

  # Last: nothing listens in the guest, and nobody knows admin's password any more, so the job's user can't become
  # admin. The build's own session ends here.
  provisioner "shell" {
    expect_disconnect = true
    inline = [
      "sudo sh -c 'launchctl disable system/com.apple.screensharing; launchctl disable system/com.openssh.sshd; launchctl disable system/com.apple.pfctl; dscl . -passwd /Users/admin \"$(openssl rand -base64 33)\"; rm -f /etc/sudoers.d/admin-nopasswd; systemsetup -f -setremotelogin off'",
    ]
  }
}
