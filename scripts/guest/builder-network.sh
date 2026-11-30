# Installed only by the experimental Firecracker builder. The root oneshot
# runs before networkd, which normally drops to systemd-network and cannot
# write the per-instance config itself.
mkdir -p /usr/local/libexec /etc/systemd/system
cat > /usr/local/libexec/coop-instance-network.sh <<'INSTANCE_NET_EOF'
#!/bin/bash
set -euo pipefail
ip=''
name=''
for arg in $(</proc/cmdline); do
    case "$arg" in
        coop.ip=*) ip=${arg#coop.ip=} ;;
        coop.hostname=*) name=${arg#coop.hostname=} ;;
    esac
done
[[ $ip =~ ^172\.16\.0\.([2-9]|[1-9][0-9]|1[0-9][0-9]|2[0-4][0-9]|25[0-4])$ ]]
[[ $name =~ ^coop-[A-Za-z0-9]+(-[A-Za-z0-9]+)*$ && ${#name} -le 63 ]]
cat > /etc/systemd/network/10-eth0.network <<NETEOF
[Match]
Name=eth0

[Network]
Address=${ip}/24
Gateway=172.16.0.1
DNS=8.8.8.8
DNS=8.8.4.4
NETEOF
printf '%s\n' "$name" > /etc/hostname
printf '%s' "$name" > /proc/sys/kernel/hostname
sed -i '/^127\.0\.1\.1[[:space:]]/d' /etc/hosts
printf '127.0.1.1 %s\n' "$name" >> /etc/hosts
INSTANCE_NET_EOF
chmod 0755 /usr/local/libexec/coop-instance-network.sh
cat > /etc/systemd/system/coop-instance-network.service <<'INSTANCE_NET_UNIT_EOF'
[Unit]
Description=Apply coop instance network identity before networkd
DefaultDependencies=no
After=local-fs.target
Before=sysinit.target systemd-networkd.service

[Service]
Type=oneshot
ExecStart=/bin/bash /usr/local/libexec/coop-instance-network.sh

[Install]
WantedBy=sysinit.target
INSTANCE_NET_UNIT_EOF
systemctl daemon-reload
systemctl enable coop-instance-network.service
