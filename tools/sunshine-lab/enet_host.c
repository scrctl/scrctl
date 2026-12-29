/* POSIX bridge for the cgutman/enet fork. No input handling.
 * stdout is a private pipe to host.py carrying ENet events and sealed packets.
 */
#include <enet/enet.h>
#include <arpa/inet.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>

int main(int argc, char **argv) {
    if (argc != 2) return 2;
    long port = strtol(argv[1], NULL, 10);
    if (port < 1024 || port > 65535 || enet_initialize() < 0) return 2;
    struct sockaddr_in local = {
        .sin_family = AF_INET,
        .sin_port = htons((unsigned short)port),
        .sin_addr.s_addr = htonl(INADDR_LOOPBACK),
    };
    ENetAddress address = {0};
    if (enet_address_set_address(&address, (struct sockaddr *)&local, sizeof local) < 0)
        return 1;
    ENetHost *host = enet_host_create(AF_INET, &address, 1, 48, 0, 0);
    if (!host) return 1;
    puts("ready");
    fflush(stdout);
    struct pollfd parent = {.fd = 0, .events = POLLIN};
    /* Closing the parent's pipe also stops the bridge after an abrupt exit. */
    while (poll(&parent, 1, 0) == 0) {
        ENetEvent event;
        int result = enet_host_service(host, &event, 50);
        if (result < 0) break;
        if (!result) continue;
        switch (event.type) {
        case ENET_EVENT_TYPE_CONNECT:
            printf("connect %u\n", (unsigned)event.data);
            break;
        case ENET_EVENT_TYPE_DISCONNECT:
            puts("disconnect");
            break;
        case ENET_EVENT_TYPE_RECEIVE:
            if (event.packet->dataLength <= 4096) {
                for (size_t i = 0; i < event.packet->dataLength; ++i)
                    printf("%02x", event.packet->data[i]);
                putchar('\n');
            }
            enet_packet_destroy(event.packet);
            break;
        default:
            break;
        }
        fflush(stdout);
    }
    enet_host_destroy(host);
    enet_deinitialize();
    return 0;
}
