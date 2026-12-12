// A virtual USB host controller with one root port, built on IOUSBHostControllerInterface, for one
// redirected device. The controller, port, device and endpoint state machines live here; the USB
// transfers themselves are handed to the caller (Rust), which performs them over usbredir and
// reports back with aur_hci_complete.
//
// Threading: callbacks run on the controller's serial dispatch queue and must not block. Every
// function here may be called from any thread.

#ifndef AUR_HCI_H
#define AUR_HCI_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

typedef struct aur_hci aur_hci;

typedef struct {
    void *ctx;
    // A transfer to perform. `endpoint` is the USB endpoint address (bit 7 = IN). For control
    // transfers `setup` points at the 8-byte SETUP packet, otherwise it is NULL. For OUT transfers
    // `out` holds the bytes to send (valid only during the call); for IN transfers `in_length` is
    // how many bytes the kernel asked for.
    void (*transfer)(void *ctx, uint64_t token, uint8_t endpoint, const uint8_t *setup, const uint8_t *out,
                     uint32_t out_length, uint32_t in_length);
    // Transfers on this endpoint were abandoned (endpoint paused, reset or destroyed): stop them.
    // Their completions are ignored.
    void (*abort)(void *ctx, uint8_t endpoint);
    // Something worth logging. level: 0 debug, 1 info, 2 warning. fatal: the controller is gone.
    void (*log)(void *ctx, int level, bool fatal, const char *message);
} aur_hci_callbacks;

// Status values, IOUSBHostCIMessageStatus.
enum {
    AUR_STATUS_SUCCESS = 1,
    AUR_STATUS_OFFLINE = 2,
    AUR_STATUS_BAD_ARGUMENT = 4,
    AUR_STATUS_TIMEOUT = 5,
    AUR_STATUS_TRANSACTION_ERROR = 9,
    AUR_STATUS_OVERRUN = 10,
    AUR_STATUS_STALL = 11,
    AUR_STATUS_ERROR = 13,
};

// Speed values, IOUSBHostCIDeviceSpeed.
enum {
    AUR_SPEED_FULL = 1,
    AUR_SPEED_LOW = 2,
    AUR_SPEED_HIGH = 3,
    AUR_SPEED_SUPER = 4,
};

// Creates the controller. Returns NULL and writes a message into `error` on failure (most often:
// the process lacks the com.apple.developer.usb.host-controller-interface entitlement).
aur_hci *aur_hci_create(aur_hci_callbacks callbacks, uint8_t speed, char *error, size_t error_length);

// Plugs the device into the root port, or unplugs it.
void aur_hci_set_connected(aur_hci *hci, bool connected);

// Finishes a transfer. IN transfers: `data` and `length` are what the device sent. OUT
// transfers: `data` is NULL and `length` is how many bytes the device took.
void aur_hci_complete(aur_hci *hci, uint64_t token, int status, const uint8_t *data, uint32_t length);

// Destroys the controller. No callback runs after this returns.
void aur_hci_destroy(aur_hci *hci);

#endif
