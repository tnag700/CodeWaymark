# Only the disposable fixtures from the existing broker images enter the guests.
ARG BASE=alpine:3.24
FROM nats:2.11-alpine AS nats
FROM rabbitmq:4.1-alpine AS rabbit
FROM ${BASE} AS kernel
RUN apk add --no-cache linux-virt kmod cpio zstd coreutils && \
    mkdir /drivers && cd /drivers && \
    for driver in virtio_pci virtio_net virtio_rng; do \
      modprobe -S "$(ls /lib/modules)" --show-depends "$driver" | awk '/^insmod/ {print $2}'; \
    done | awk '!seen[$0]++' > /paths && test -s /paths && \
    while read -r module; do case "$module" in \
      *.zst) zstd -dc "$module" > "$(basename "$module" .zst)" ;; \
      *) cp "$module" . ;; esac; basename "$module" .zst; done < /paths > /modules
COPY --from=rabbit / /guest/
COPY --from=nats /usr/local/bin/nats-server /nats-server
RUN cd /guest && mkdir -p dev proc sys run tmp && cp -a /drivers/* . && cp /modules . && \
    find . -path ./opt -prune -o -print | cpio -o -H newc > /base.cpio && \
    find opt | cpio -o -H newc > /rabbit.cpio && \
    cd / && echo nats-server | cpio -o -H newc > /nats.cpio
FROM ${BASE}
RUN apk add --no-cache qemu-system-x86_64 python3
COPY --from=kernel /boot/vmlinuz-virt /kernel
COPY --from=kernel /base.cpio /nats.cpio /rabbit.cpio /
COPY init.sh /init
RUN sed -i 's/\r$//' /init && chmod +x /init && echo init | cpio -o -H newc > /init.cpio
COPY machines.py /machines.py
ENTRYPOINT ["python3", "-B", "/machines.py"]
