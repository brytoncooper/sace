#!/usr/bin/env bash
set -euo pipefail
target=/opt/sace-bench
install -d -m 0755 "$target"
exec 9>/run/lock/sace-bench-storage.lock
flock 9

if mountpoint -q "$target"; then
    exit 0
fi

# A previously configured volume must remount successfully. Never silently
# start writing to the root filesystem when an existing scratch volume fails.
if findmnt --fstab --mountpoint "$target" >/dev/null; then
    mount "$target"
    exit 0
fi

udevadm settle
devices=()
root=$(findmnt -n -o SOURCE /)
root_disk=$(lsblk -snpo NAME "$root")
for disk in /dev/nvme*n*; do
    [[ -b "$disk" ]] || continue
    [[ $(lsblk -dnro TYPE "$disk") == disk ]] || continue
    [[ $(lsblk -dno MODEL "$disk" | xargs) == 'Amazon EC2 NVMe Instance Storage' ]] || continue
    if grep -Fxq "$disk" <<<"$root_disk"; then
        continue
    fi
    signatures=$(wipefs --noheadings --output TYPE "$disk")
    # Fail closed on pre-existing filesystems, partitions, mounts, or holders.
    if [[ -n "$signatures" || $(lsblk -nro TYPE "$disk") != disk ]]; then
        echo "Refusing to overwrite previously used instance storage: $disk" >&2
        exit 1
    fi
    devices+=("$disk")
done

if (( ${#devices[@]} > 0 )) && [[ -n $(ls -A "$target") ]]; then
    echo "Refusing to hide pre-existing files under $target" >&2
    exit 1
fi
case ${#devices[@]} in
    0)
        echo "Using gp3 root volume for $target"
        exit 0
        ;;
    1) volume=${devices[0]} ;;
    *)
        volume=/dev/md/sace-bench
        mkdir -p /dev/md
        mdadm --create "$volume" --metadata=1.2 --name=sace-bench --level=0 \
            --raid-devices="${#devices[@]}" "${devices[@]}"
        mdadm --detail --scan "$volume" >> /etc/mdadm/mdadm.conf
        ;;
esac

mkfs.ext4 -q -m 0 -L sace-bench "$volume"
uuid=$(blkid -s UUID -o value "$volume")
[[ -n "$uuid" ]]
printf 'UUID=%s %s ext4 defaults,nosuid,nodev,nofail 0 2\n' "$uuid" "$target" >> /etc/fstab
mount "$target"
