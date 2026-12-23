#!/bin/sh
set -eu
export PATH=/opt/rabbitmq/sbin:/opt/erlang/bin:/sbin:/bin:/usr/sbin:/usr/bin
mount -t devtmpfs devtmpfs /dev
exec >/dev/ttyS0 2>&1
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mkdir -p /dev/pts /dev/shm
mount -t devpts devpts /dev/pts
mount -t tmpfs tmpfs /dev/shm
while read -r driver; do insmod "/$driver"; done </modules
hostname "n$node"
printf '127.0.0.1 localhost\n10.77.0.1 n1\n10.77.0.2 n2\n10.77.0.3 n3\n' >/etc/hosts
ip link set lo up
ip link set eth0 up
ip addr add "10.77.0.$node/24" dev eth0
ip link set eth1 up
ip addr add 10.0.2.15/24 dev eth1
ip route add default via 10.0.2.2 dev eth1
exec 3<>/dev/ttyS1
stty raw -echo <&3
echo "BOOT $(cat /proc/sys/kernel/random/boot_id)"
if [ -x /nats-server ]; then
    routes=
    for i in 1 2 3; do
        if [ "$i" != "$node" ]; then routes="$routes,nats://10.77.0.$i:6222"; fi
    done
    exec /nats-server -n "n$node" -js --cluster_name gw --cluster "nats://10.77.0.$node:6222" \
        --routes "${routes#,}" --no_advertise
fi

# Credentials exist only for this set of guest kernels.
read -r cookie password <&3
echo OK >&3
echo "Starting RabbitMQ"
export HOME=/var/lib/rabbitmq
export RABBITMQ_SERVER_ADDITIONAL_ERL_ARGS="+S 2:2 -kernel net_ticktime 12"
export RABBITMQ_CTL_ERL_ARGS="+S 1:1"
mkdir -p "$HOME" /etc/rabbitmq/conf.d
echo "$cookie" >"$HOME/.erlang.cookie"
chmod 600 "$HOME/.erlang.cookie"
chown rabbitmq:rabbitmq "$HOME/.erlang.cookie" "$HOME"
cat >/etc/rabbitmq/conf.d/20-cluster.conf <<EOF
cluster_formation.classic_config.nodes.1 = rabbit@n1
default_user = fixture
default_pass = $password
EOF
unset cookie password
su-exec rabbitmq rabbitmq-server &
while read -r action; do
    case "$action" in
      members) su-exec rabbitmq rabbitmqctl -q --formatter json cluster_status --timeout 20 >&3 || true ;;
      queues) su-exec rabbitmq rabbitmqctl -q --formatter json list_queues name type state members online leader messages_ready messages_unacknowledged --timeout 20 >&3 || true ;;
    esac
    echo END >&3
done <&3
