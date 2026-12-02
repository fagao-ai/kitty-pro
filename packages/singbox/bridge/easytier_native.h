#ifndef KITTY_EASYTIER_NATIVE_H
#define KITTY_EASYTIER_NATIVE_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

/* easytier-ffi network management (see native/third_party/easytier). */
int parse_config(const char *cfg);
int run_network_instance(const char *cfg);
int delete_network_instance(const char **names, size_t length);
typedef struct {
    const char *key;
    const char *value;
} KittyEasyTierKV;
int list_instance(KittyEasyTierKV *infos, size_t max_length);
int collect_network_infos(KittyEasyTierKV *infos, size_t max_length);
void get_error_msg(const char **out);
void free_string(const char *s);

/* Native data-plane ABI v3. */
typedef struct {
    uint16_t family; /* 4 */
    uint16_t port;   /* native endian */
    uint8_t address[16];
} KittyEasyTierAddr;

typedef struct {
    uint64_t operation_id;
    uint16_t operation_kind;
    uint16_t status; /* 0 or DataPlaneErrorKind */
} KittyEasyTierCompletion;

int data_plane_session_open(const char *inst_name, uint64_t *out_session);
int data_plane_session_close(uint64_t session);
int data_plane_tcp_connect_submit(uint64_t session, KittyEasyTierAddr peer,
                                  uint64_t timeout_ms, uint64_t *out_op);
int data_plane_tcp_read_submit(uint64_t session, uint64_t stream,
                               uint32_t max_len, uint64_t *out_op);
int data_plane_tcp_write_submit(uint64_t session, uint64_t stream,
                                const uint8_t *data, uint32_t len,
                                uint64_t *out_op);
int data_plane_udp_bind_submit(uint64_t session, uint16_t local_port,
                               uint64_t timeout_ms, uint64_t *out_op);
int data_plane_udp_receive_submit(uint64_t session, uint64_t socket,
                                  uint32_t max_len, uint64_t *out_op);
int data_plane_udp_send_submit(uint64_t session, uint64_t socket,
                               KittyEasyTierAddr peer, const uint8_t *data,
                               uint32_t len, uint64_t *out_op);
int data_plane_resource_deadline_set(uint64_t session, uint64_t resource,
                                     uint32_t direction, uint64_t timeout_ms);
int data_plane_operation_cancel(uint64_t session, uint64_t operation);
int data_plane_operation_free(uint64_t session, uint64_t operation);
int data_plane_resource_close(uint64_t session, uint64_t resource);
int data_plane_completion_wait(uint64_t session, uint64_t timeout_ms);
int data_plane_completion_drain(uint64_t session,
                                KittyEasyTierCompletion *completions,
                                uint32_t capacity);
int data_plane_result_size(uint64_t session, uint64_t operation,
                           uint32_t *out_size);
int data_plane_tcp_connect_result_take(uint64_t session, uint64_t operation,
                                       uint64_t *out_stream,
                                       KittyEasyTierAddr *out_local,
                                       KittyEasyTierAddr *out_peer);
int data_plane_tcp_read_result_take(uint64_t session, uint64_t operation,
                                    uint8_t *data, uint32_t capacity,
                                    uint32_t *out_len, bool *out_eof);
int data_plane_tcp_write_result_take(uint64_t session, uint64_t operation,
                                     uint32_t *out_len);
int data_plane_udp_bind_result_take(uint64_t session, uint64_t operation,
                                    uint64_t *out_socket,
                                    KittyEasyTierAddr *out_local);
int data_plane_udp_receive_result_take(uint64_t session, uint64_t operation,
                                       uint8_t *data, uint32_t capacity,
                                       uint32_t *out_len,
                                       KittyEasyTierAddr *out_peer,
                                       bool *out_truncated);
int data_plane_udp_send_result_take(uint64_t session, uint64_t operation,
                                    uint32_t *out_len);

/* Kitty shim additions (native/src/lib.rs). */
typedef void (*KittyEasyTierLogFn)(int level, const char *message);
void kitty_easytier_set_protect(int (*protect)(int fd));
void kitty_easytier_set_log(KittyEasyTierLogFn callback, int max_level);

/* Defined in easytier_native_log.go's preamble; external linkage so the
   other translation units' calls resolve at link time. */
void kitty_easytier_install_log(int max_level);

#endif
