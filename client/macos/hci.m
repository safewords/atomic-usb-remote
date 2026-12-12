// See hci.h. Written from Apple's IOUSBHostControllerInterface headers (macOS SDK); the command
// handling follows the "command handling expectations" documented in
// IOUSBHostControllerInterfaceDefinitions.h, step by step.

#import <Foundation/Foundation.h>
#import <IOUSBHost/IOUSBHost.h>
#import <mach/mach_time.h>

#include "hci.h"

static const NSUInteger kPort = 1;
static const NSUInteger kDeviceAddress = 1;

static IOUSBHostCIMessageType TypeOf(const IOUSBHostCIMessage *m) { return IOUSBHostCIMessageTypeFromMessage(m); }
static BOOL IsValid(const IOUSBHostCIMessage *m) { return (m->control & IOUSBHostCIMessageControlValid) != 0; }
static uint32_t NormalLength(const IOUSBHostCIMessage *m) {
    return (m->data0 & IOUSBHostCINormalTransferData0Length) >> IOUSBHostCINormalTransferData0LengthPhase;
}

// The message after `m` in an endpoint's transfer ring, following a valid link.
static const IOUSBHostCIMessage *NextMessage(const IOUSBHostCIMessage *m) {
    const IOUSBHostCIMessage *next = m + 1;
    if (TypeOf(next) == IOUSBHostCIMessageTypeLink && IsValid(next)) {
        next = (const IOUSBHostCIMessage *)(uintptr_t)next->data1;
    }
    return next;
}

@interface AUREndpoint : NSObject {
   @public
    // The messages making up the transfer in flight (one, or a control transfer's two or three).
    const IOUSBHostCIMessage *_messages[3];
}
@property(nonatomic, strong) IOUSBHostCIEndpointStateMachine *machine;
@property(nonatomic) uint8_t address;
@property(nonatomic) uint64_t token;  // of the transfer in flight; 0 when idle
@property(nonatomic) NSUInteger messageCount;
@property(nonatomic) BOOL input;
@end

@implementation AUREndpoint
@end

@interface AURHci : NSObject {
   @public
    aur_hci_callbacks _callbacks;
    IOUSBHostControllerInterface *_controller;
    IOUSBHostCIDeviceStateMachine *_device;
    NSMutableDictionary<NSNumber *, AUREndpoint *> *_endpoints;
    IOUSBHostCIDeviceSpeed _speed;
    BOOL _wantConnected;
    BOOL _destroyed;
    uint64_t _nextToken;
}
@end

static NSHashTable<AURHci *> *gControllers;

static void Log(AURHci *hci, int level, BOOL fatal, NSString *message) {
    if (hci->_callbacks.log) hci->_callbacks.log(hci->_callbacks.ctx, level, fatal, message.UTF8String);
}

static void InterestHandler(void *refCon, io_service_t service, uint32_t messageType, void *argument) {
    (void)refCon;
    (void)service;
    NSArray<AURHci *> *all;
    @synchronized(gControllers) {
        all = gControllers.allObjects;
    }
    for (AURHci *hci in all) {
        dispatch_async(hci->_controller.queue, ^{
            if (hci->_destroyed) return;
            Log(hci, 2, YES,
                [NSString stringWithFormat:@"USB host controller interface message %#x (argument %p): the controller "
                                           @"is gone",
                                           messageType, argument]);
        });
    }
}

@implementation AURHci

- (NSString *)describe:(const IOUSBHostCIMessage *)m {
    return [_controller descriptionForMessage:m];
}

#pragma mark commands

- (void)handleCommand:(IOUSBHostCIMessage)command {
    if (_destroyed) return;
    IOUSBHostCIMessageType type = TypeOf(&command);
    Log(self, 0, NO, [NSString stringWithFormat:@"command %@", [self describe:&command]]);
    NSError *error = nil;
    if (type >= IOUSBHostCIMessageTypeControllerPowerOn && type <= IOUSBHostCIMessageTypeControllerFrameNumber) {
        [self controllerCommand:&command];
    } else if (type >= IOUSBHostCIMessageTypePortPowerOn && type <= IOUSBHostCIMessageTypePortStatus) {
        [self portCommand:&command];
    } else if (type >= IOUSBHostCIMessageTypeDeviceCreate && type <= IOUSBHostCIMessageTypeDeviceUpdate) {
        [self deviceCommand:&command];
    } else if (type >= IOUSBHostCIMessageTypeEndpointCreate && type <= IOUSBHostCIMessageTypeEndpointSetNextTransfer) {
        [self endpointCommand:&command];
    } else {
        Log(self, 2, NO, [NSString stringWithFormat:@"unexpected command %@", [self describe:&command]]);
    }
    (void)error;
}

- (void)controllerCommand:(const IOUSBHostCIMessage *)command {
    IOUSBHostCIControllerStateMachine *machine = _controller.controllerStateMachine;
    NSError *error = nil;
    if (![machine inspectCommand:command error:&error]) {
        Log(self, 2, NO, [NSString stringWithFormat:@"controller command refused: %@", error]);
        [machine respondToCommand:command status:IOUSBHostCIMessageStatusNotPermitted error:nil];
        return;
    }
    if (TypeOf(command) == IOUSBHostCIMessageTypeControllerFrameNumber) {
        // Frames are 1 ms of mach time since the controller started; only isochronous endpoints
        // care, and they are not supported.
        mach_timebase_info_data_t base;
        mach_timebase_info(&base);
        uint64_t now = mach_absolute_time();
        uint64_t perFrame = 1000000ull * base.denom / base.numer;
        uint64_t frame = now / perFrame;
        [machine respondToCommand:command
                           status:IOUSBHostCIMessageStatusSuccess
                            frame:frame
                        timestamp:frame * perFrame
                            error:&error];
        return;
    }
    [machine respondToCommand:command status:IOUSBHostCIMessageStatusSuccess error:&error];
}

- (void)portCommand:(const IOUSBHostCIMessage *)command {
    NSError *error = nil;
    IOUSBHostCIPortStateMachine *port = [_controller getPortStateMachineForCommand:command error:&error];
    if (!port || ![port inspectCommand:command error:&error]) {
        Log(self, 2, NO, [NSString stringWithFormat:@"port command refused: %@", error]);
        [port respondToCommand:command status:IOUSBHostCIMessageStatusNotPermitted error:nil];
        return;
    }
    switch (TypeOf(command)) {
        case IOUSBHostCIMessageTypePortPowerOn:
            port.powered = YES;
            break;
        case IOUSBHostCIMessageTypePortPowerOff:
            port.powered = NO;
            break;
        case IOUSBHostCIMessageTypePortReset:
        case IOUSBHostCIMessageTypePortResume:
            [port updateLinkState:IOUSBHostCILinkStateU0 speed:_speed inhibitLinkStateChange:NO error:&error];
            break;
        case IOUSBHostCIMessageTypePortSuspend:
            [port updateLinkState:IOUSBHostCILinkStateU3 speed:_speed inhibitLinkStateChange:NO error:&error];
            break;
        case IOUSBHostCIMessageTypePortDisable:
            [port updateLinkState:IOUSBHostCILinkStateDisabled speed:_speed inhibitLinkStateChange:NO error:&error];
            break;
        default:
            break;
    }
    if (error) Log(self, 2, NO, [NSString stringWithFormat:@"port: %@", error]);
    [port respondToCommand:command status:IOUSBHostCIMessageStatusSuccess error:&error];
    // A device plugged in before the port had power shows up once it has.
    if (TypeOf(command) == IOUSBHostCIMessageTypePortPowerOn && _wantConnected) port.connected = YES;
}

- (void)deviceCommand:(const IOUSBHostCIMessage *)command {
    NSError *error = nil;
    if (TypeOf(command) == IOUSBHostCIMessageTypeDeviceCreate) {
        IOUSBHostCIDeviceStateMachine *device =
            [[IOUSBHostCIDeviceStateMachine alloc] initWithInterface:_controller command:command error:&error];
        if (!device) {
            Log(self, 2, NO, [NSString stringWithFormat:@"device create: %@", error]);
            IOUSBHostCIMessage reply = *command;
            reply.control = (reply.control & ~(IOUSBHostCIMessageControlStatus | IOUSBHostCIMessageControlNoResponse)) |
                            (IOUSBHostCIMessageStatusNoResources << IOUSBHostCIMessageControlStatusPhase) |
                            IOUSBHostCIMessageControlValid;
            [_controller enqueueInterrupt:&reply error:nil];
            return;
        }
        _device = device;
        [device respondToCommand:command
                          status:IOUSBHostCIMessageStatusSuccess
                   deviceAddress:kDeviceAddress
                           error:&error];
        return;
    }
    IOUSBHostCIDeviceStateMachine *device = _device;
    if (!device || ![device inspectCommand:command error:&error]) {
        Log(self, 2, NO, [NSString stringWithFormat:@"device command refused: %@", error]);
        [device respondToCommand:command status:IOUSBHostCIMessageStatusNotPermitted error:nil];
        return;
    }
    [device respondToCommand:command status:IOUSBHostCIMessageStatusSuccess error:&error];
    if (TypeOf(command) == IOUSBHostCIMessageTypeDeviceDestroy) _device = nil;
}

- (void)endpointCommand:(const IOUSBHostCIMessage *)command {
    NSError *error = nil;
    uint8_t address = (command->data0 & IOUSBHostCICommandMessageData0EndpointAddress) >>
                      IOUSBHostCICommandMessageData0EndpointAddressPhase;
    if (TypeOf(command) == IOUSBHostCIMessageTypeEndpointCreate) {
        IOUSBHostCIEndpointStateMachine *machine =
            [[IOUSBHostCIEndpointStateMachine alloc] initWithInterface:_controller command:command error:&error];
        if (!machine) {
            Log(self, 2, NO, [NSString stringWithFormat:@"endpoint %#x create: %@", address, error]);
            IOUSBHostCIMessage reply = *command;
            reply.control = (reply.control & ~(IOUSBHostCIMessageControlStatus | IOUSBHostCIMessageControlNoResponse)) |
                            (IOUSBHostCIMessageStatusNoResources << IOUSBHostCIMessageControlStatusPhase) |
                            IOUSBHostCIMessageControlValid;
            [_controller enqueueInterrupt:&reply error:nil];
            return;
        }
        AUREndpoint *endpoint = [AUREndpoint new];
        endpoint.machine = machine;
        endpoint.address = address;
        _endpoints[@(address)] = endpoint;
        [machine respondToCommand:command status:IOUSBHostCIMessageStatusSuccess error:&error];
        return;
    }
    AUREndpoint *endpoint = _endpoints[@(address)];
    if (!endpoint || ![endpoint.machine inspectCommand:command error:&error]) {
        Log(self, 2, NO, [NSString stringWithFormat:@"endpoint %#x command refused: %@", address, error]);
        [endpoint.machine respondToCommand:command status:IOUSBHostCIMessageStatusNotPermitted error:nil];
        return;
    }
    switch (TypeOf(command)) {
        case IOUSBHostCIMessageTypeEndpointPause:
        case IOUSBHostCIMessageTypeEndpointDestroy:
            [self stopEndpoint:endpoint];
            break;
        default:
            break;
    }
    [endpoint.machine respondToCommand:command status:IOUSBHostCIMessageStatusSuccess error:&error];
    if (TypeOf(command) == IOUSBHostCIMessageTypeEndpointDestroy) [_endpoints removeObjectForKey:@(address)];
}

// Abandons the transfer in flight, reporting it as stopped by the pause, as the headers ask.
- (void)stopEndpoint:(AUREndpoint *)endpoint {
    if (endpoint.token == 0) return;
    endpoint.token = 0;
    _callbacks.abort(_callbacks.ctx, endpoint.address);
    const IOUSBHostCIMessage *current = endpoint.machine.currentTransferMessage;
    if (current && endpoint.messageCount > 0 && current == endpoint->_messages[0] &&
        endpoint.machine.endpointState == IOUSBHostCIEndpointStateActive) {
        NSError *error = nil;
        if (![endpoint.machine enqueueTransferCompletionForMessage:current
                                                            status:IOUSBHostCIMessageStatusEndpointStopped
                                                    transferLength:0
                                                             error:&error]) {
            Log(self, 1, NO, [NSString stringWithFormat:@"endpoint %#x stop completion: %@", endpoint.address, error]);
        }
    }
    endpoint.messageCount = 0;
}

#pragma mark transfers

- (void)handleDoorbells:(IOUSBHostCIDoorbell *)doorbells count:(uint32_t)count {
    if (_destroyed) return;
    for (uint32_t i = 0; i < count; i++) {
        uint8_t address =
            (doorbells[i] & IOUSBHostCIDoorbellEndpointAddress) >> IOUSBHostCIDoorbellEndpointAddressPhase;
        AUREndpoint *endpoint = _endpoints[@(address)];
        NSError *error = nil;
        if (!endpoint || ![endpoint.machine processDoorbell:doorbells[i] error:&error]) {
            Log(self, 1, NO, [NSString stringWithFormat:@"doorbell for endpoint %#x refused: %@", address, error]);
            continue;
        }
        [self pump:endpoint];
    }
}

// Hands the endpoint's next transfer to the caller, if it is idle and one is queued.
- (void)pump:(AUREndpoint *)endpoint {
    if (endpoint.token != 0 || endpoint.machine.endpointState != IOUSBHostCIEndpointStateActive) return;
    const IOUSBHostCIMessage *first = endpoint.machine.currentTransferMessage;
    if (!first || !IsValid(first)) return;
    uint64_t token = ++_nextToken;

    switch (TypeOf(first)) {
        case IOUSBHostCIMessageTypeSetupTransfer: {
            uint8_t setup[8];
            memcpy(setup, &first->data1, 8);  // bmRequestType..wLength, little-endian, as on the wire
            BOOL input = (setup[0] & 0x80) != 0;
            const IOUSBHostCIMessage *next = NextMessage(first);
            if (!IsValid(next)) return;  // the rest is not written yet; wait for the next doorbell
            const IOUSBHostCIMessage *dataStage = NULL, *statusStage = next;
            if (TypeOf(next) == IOUSBHostCIMessageTypeNormalTransfer) {
                dataStage = next;
                statusStage = NextMessage(next);
                if (!IsValid(statusStage)) return;
            }
            endpoint->_messages[0] = first;
            endpoint.messageCount = 1;
            if (dataStage) endpoint->_messages[endpoint.messageCount++] = dataStage;
            if (TypeOf(statusStage) == IOUSBHostCIMessageTypeStatusTransfer)
                endpoint->_messages[endpoint.messageCount++] = statusStage;
            endpoint.input = input;
            endpoint.token = token;
            uint32_t length = dataStage ? NormalLength(dataStage) : 0;
            const uint8_t *out = (!input && dataStage) ? (const uint8_t *)(uintptr_t)dataStage->data1 : NULL;
            _callbacks.transfer(_callbacks.ctx, token, 0, setup, out, input ? 0 : length, input ? length : 0);
            return;
        }
        case IOUSBHostCIMessageTypeNormalTransfer: {
            BOOL input = (endpoint.address & 0x80) != 0;
            uint32_t length = NormalLength(first);
            endpoint->_messages[0] = first;
            endpoint.messageCount = 1;
            endpoint.input = input;
            endpoint.token = token;
            const uint8_t *out = input ? NULL : (const uint8_t *)(uintptr_t)first->data1;
            _callbacks.transfer(_callbacks.ctx, token, endpoint.address, NULL, out, input ? 0 : length,
                                input ? length : 0);
            return;
        }
        default: {
            // Isochronous transfers are not supported; anything else is unexpected here.
            Log(self, 2, NO, [NSString stringWithFormat:@"endpoint %#x: unsupported transfer %@", endpoint.address,
                                                        [self describe:first]]);
            NSError *error = nil;
            [endpoint.machine enqueueTransferCompletionForMessage:first
                                                           status:IOUSBHostCIMessageStatusError
                                                   transferLength:0
                                                            error:&error];
            return;
        }
    }
}

- (void)completeToken:(uint64_t)token status:(int)status data:(NSData *)data outLength:(uint32_t)outLength {
    if (_destroyed || token == 0) return;
    AUREndpoint *endpoint = nil;
    for (AUREndpoint *candidate in _endpoints.allValues) {
        if (candidate.token == token) endpoint = candidate;
    }
    if (!endpoint) return;  // abandoned meanwhile
    endpoint.token = 0;
    IOUSBHostCIEndpointStateMachine *machine = endpoint.machine;
    NSUInteger count = endpoint.messageCount;
    endpoint.messageCount = 0;
    if (machine.endpointState != IOUSBHostCIEndpointStateActive) return;

    // The data message, if any, gets the device's bytes; it is the one whose buffer the kernel reads.
    NSUInteger dataIndex = NSNotFound;
    for (NSUInteger i = 0; i < count; i++) {
        if (TypeOf(endpoint->_messages[i]) == IOUSBHostCIMessageTypeNormalTransfer) dataIndex = i;
    }
    uint32_t transferred = 0;
    if (dataIndex != NSNotFound) {
        const IOUSBHostCIMessage *m = endpoint->_messages[dataIndex];
        uint32_t capacity = NormalLength(m);
        if (endpoint.input) {
            transferred = (uint32_t)MIN((NSUInteger)capacity, data.length);
            if (transferred) memcpy((void *)(uintptr_t)m->data1, data.bytes, transferred);
            if (data.length > capacity && status == IOUSBHostCIMessageStatusSuccess)
                status = IOUSBHostCIMessageStatusOverrunError;
        } else {
            transferred = MIN(capacity, outLength);
        }
    }

    // Complete the messages in ring order. A failed control transfer reports its error on the stage
    // after SETUP (the data stage, or the status stage); the endpoint then halts and nothing after
    // it may be touched.
    for (NSUInteger i = 0; i < count; i++) {
        const IOUSBHostCIMessage *m = endpoint->_messages[i];
        if (machine.currentTransferMessage != m) {
            Log(self, 2, NO,
                [NSString stringWithFormat:@"endpoint %#x: transfer ring moved under us at %@", endpoint.address,
                                           [self describe:m]]);
            break;
        }
        BOOL isSetup = TypeOf(m) == IOUSBHostCIMessageTypeSetupTransfer;
        BOOL carriesStatus = !isSetup && (status != IOUSBHostCIMessageStatusSuccess || i == count - 1);
        IOUSBHostCIMessageStatus messageStatus =
            carriesStatus ? (IOUSBHostCIMessageStatus)status : IOUSBHostCIMessageStatusSuccess;
        if (count == 1) messageStatus = (IOUSBHostCIMessageStatus)status;
        NSUInteger length = isSetup ? 0 : transferred;
        NSError *error = nil;
        if (![machine enqueueTransferCompletionForMessage:m status:messageStatus transferLength:length error:&error]) {
            Log(self, 2, NO,
                [NSString stringWithFormat:@"endpoint %#x: completing %@: %@", endpoint.address, [self describe:m],
                                           error]);
            break;
        }
        if (messageStatus != IOUSBHostCIMessageStatusSuccess) break;
    }
    [self pump:endpoint];
}

@end

#pragma mark C interface

struct aur_hci {
    void *object;  // AURHci, retained
};

static AURHci *Object(aur_hci *hci) { return (__bridge AURHci *)hci->object; }

aur_hci *aur_hci_create(aur_hci_callbacks callbacks, uint8_t speed, char *error, size_t error_length) {
    @autoreleasepool {
        static dispatch_once_t once;
        dispatch_once(&once, ^{
            gControllers = [NSHashTable weakObjectsHashTable];
        });

        IOUSBHostCIMessage capabilities[2] = {
            {
                .control = (IOUSBHostCIMessageTypeControllerCapabilities << IOUSBHostCIMessageControlTypePhase) |
                           IOUSBHostCIMessageControlNoResponse | IOUSBHostCIMessageControlValid |
                           (1 << IOUSBHostCICapabilitiesMessageControlPortCountPhase),
                // Commands are answered at once: 2^1 s is plenty. Transfers cross the network:
                // 2^4 ms of connection latency.
                .data0 = (1 << IOUSBHostCICapabilitiesMessageData0CommandTimeoutThresholdPhase) |
                         (4 << IOUSBHostCICapabilitiesMessageData0ConnectionLatencyPhase),
                .data1 = 0,
            },
            {
                .control = (IOUSBHostCIMessageTypePortCapabilities << IOUSBHostCIMessageControlTypePhase) |
                           IOUSBHostCIMessageControlNoResponse | IOUSBHostCIMessageControlValid |
                           ((uint32_t)kPort << IOUSBHostCIPortCapabilitiesMessageControlPortNumberPhase) |
                           (0 << IOUSBHostCIPortCapabilitiesMessageControlConnectorTypePhase),  // type A
                .data0 = ((500 / 8) << IOUSBHostCIPortCapabilitiesMessageData0MaxPowerPhase),
                .data1 = 0,
            },
        };
        NSData *capabilityData = [NSData dataWithBytes:capabilities length:sizeof(capabilities)];

        AURHci *object = [AURHci new];
        object->_callbacks = callbacks;
        object->_endpoints = [NSMutableDictionary new];
        object->_speed = (IOUSBHostCIDeviceSpeed)speed;
        __weak AURHci *weak = object;
        NSError *failure = nil;
        IOUSBHostControllerInterface *controller = [[IOUSBHostControllerInterface alloc]
            initWithCapabilities:capabilityData
                           queue:nil
                 interruptRateHz:0
                           error:&failure
                  commandHandler:^(IOUSBHostControllerInterface *c, IOUSBHostCIMessage command) {
                      (void)c;
                      [weak handleCommand:command];
                  }
                 doorbellHandler:^(IOUSBHostControllerInterface *c, IOUSBHostCIDoorbell *doorbells, uint32_t count) {
                     (void)c;
                     [weak handleDoorbells:doorbells count:count];
                 }
                 interestHandler:InterestHandler];
        if (!controller) {
            snprintf(error, error_length, "%s",
                     (failure.localizedDescription ?: @"IOUSBHostControllerInterface could not be created").UTF8String);
            return NULL;
        }
        object->_controller = controller;
        @synchronized(gControllers) {
            [gControllers addObject:object];
        }
        aur_hci *hci = calloc(1, sizeof(aur_hci));
        hci->object = (__bridge_retained void *)object;
        return hci;
    }
}

void aur_hci_set_connected(aur_hci *hci, bool connected) {
    AURHci *object = Object(hci);
    dispatch_sync(object->_controller.queue, ^{
        if (object->_destroyed) return;
        object->_wantConnected = connected;
        IOUSBHostCIPortStateMachine *port = [object->_controller getPortStateMachineForPort:kPort error:nil];
        // Only a powered port can report a connection; PortPowerOn catches up otherwise.
        if (port.powered) port.connected = connected;
    });
}

void aur_hci_complete(aur_hci *hci, uint64_t token, int status, const uint8_t *data, uint32_t length) {
    AURHci *object = Object(hci);
    NSData *copy = [NSData dataWithBytes:data length:data ? length : 0];
    uint32_t outLength = data ? 0 : length;
    dispatch_async(object->_controller.queue, ^{
        [object completeToken:token status:status data:copy outLength:outLength];
    });
}

void aur_hci_destroy(aur_hci *hci) {
    AURHci *object = (__bridge_transfer AURHci *)hci->object;
    dispatch_sync(object->_controller.queue, ^{
        object->_destroyed = YES;
    });
    @synchronized(gControllers) {
        [gControllers removeObject:object];
    }
    [object->_controller destroy];
    free(hci);
}
