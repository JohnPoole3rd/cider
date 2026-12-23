# Making the macOS VM lighter

The bridge only needs **Messages.app + imsg** running and signed in. Everything else in a
default macOS install is optional. Here's how to keep the VM small and fast.

## 1. Right‑size the resources (biggest win)

| Resource | Lean (text‑only bridge) | Roomy (20‑person group + headroom) |
|---|---|---|
| **RAM** | 4 GB (`-m 4096`) | 8 GB (`-m 8192`) |
| **vCPU** | 2 (`-smp 2`) | 4–8 (`-smp 4` / `-smp 8`) |
| **Disk** | 40–60 GB | 80–120 GB |

Set RAM/CPU through the `EXTRA` env (QEMU flags) in the compose file or `run-podman.sh`:

```
EXTRA="-m 8192 -smp 4"     # what the repo ships with
EXTRA="-m 4096 -smp 2"     # very lean
```

4 GB / 2 cores is plenty for a bridge that only relays text. Bump to 8 GB / 4 cores if 20
people chat heavily, or if you also run the agent inside the VM.

**Disk:** the default image provisions a large disk. For a lean setup start small — use the
`naked` Docker‑OSX image with a ~60 GB `.img`, or shrink after first boot. Messages + imsg +
months of history fit comfortably in 60 GB (no Xcode, no big apps).

## 2. Pick the lightest macOS that works

imsg needs **macOS 14+**. **Sonoma (14)** is the lightest viable choice and is what the repo
ships with. Sequoia (15) / Tahoe (16) also work but pull more background services.
Older = fewer daemons by default.

## 3. Disable heavy macOS services (inside the VM)

These cut background noise and speed up the VM. Run in the VM's terminal (or over SSH):

```bash
# Turn off Spotlight indexing (big I/O saver on a VM)
sudo mdutil -a -i off

# Auto-login (headless bridge doesn't need to sit at a login screen)
sudo defaults write /Library/Preferences/com.apple.loginwindow autoLoginUser -string "user"
# …or set it in System Settings -> Users & Groups -> Automatic login

# Defer automatic updates
sudo softwareupdate --schedule off

# Lighter GUI (only matters if you open VNC)
defaults write com.apple.universalaccess reduceMotion -bool true
defaults write com.apple.universalaccess reduceTransparency -bool true
```

Or use **osx‑optimizer** (sickcodes), which bundles these VM tweaks:
<https://github.com/sickcodes/osx-optimizer>

## 4. Run headless

You don't need a persistent GUI. The image runs headless (Xvfb); reach Messages over
**SSH/VNC only when needed**. imsg launches Messages.app on demand for sending, so the VM can
sit idle and only wake up for messages.

## 5. Keep only what the bridge needs

- **Required:** Messages.app (signed in), imsg, Full Disk Access + Automation permissions.
- **Skip:** Xcode, iMovie/GarageBand, heavy iCloud sync, extra accounts, Siri, Time Machine.
- One Apple ID, one group, text‑only → the VM stays small and fast.

## Quick reference

The repo already ships lean defaults: **macOS Sonoma (14), 8 GB RAM, 4 vCPU**, named volume
for the disk. Bump `-m`/`-smp` in `EXTRA` (compose) or `-e EXTRA=` (`run-podman.sh`) if you
need more headroom — or drop to `-m 4096 -smp 2` for a very lean text‑only bridge.