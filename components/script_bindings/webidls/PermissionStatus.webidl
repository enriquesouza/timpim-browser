/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

 // https://w3c.github.io/permissions/#permissionstatus

dictionary PermissionDescriptor {
  required PermissionName name;
};

enum PermissionState {
  "granted",
  "denied",
  "prompt",
};

enum PermissionName {
  "geolocation",
  "notifications",
  "push",
  "midi",
  "camera",
  "microphone",
  "speaker",
  "device-info",
  "background-sync",
  "bluetooth",
  "persistent-storage",
  "screen-wake-lock",
  "gamepad",
  // Permission names from the W3C Permissions registry and the specs that
  // extend `PermissionName` (Web NFC, Screen Capture, Window Management,
  // Local Font Access, Storage Access, Idle Detection, Periodic Background
  // Sync, Background Fetch, Captured Surface Control, Payment Handler,
  // Audio Output Devices, WebXR, Generic Sensor, Async Clipboard and
  // Local Network Access).
  "nfc",
  "display-capture",
  "window-management",
  "local-fonts",
  "storage-access",
  "idle-detection",
  "periodic-background-sync",
  "background-fetch",
  "captured-surface-control",
  "payment-handler",
  "speaker-selection",
  "xr-spatial-tracking",
  "accelerometer",
  "ambient-light-sensor",
  "gyroscope",
  "magnetometer",
  "clipboard-read",
  "clipboard-write",
  "local-network",
  "loopback-network",
  "local-network-access",
};

[Pref="dom_permissions_enabled", Exposed=(Window,Worker)]
interface PermissionStatus : EventTarget {
  readonly attribute PermissionState state;
  attribute EventHandler onchange;
};

dictionary PushPermissionDescriptor : PermissionDescriptor {
  boolean userVisibleOnly = false;
};

dictionary MidiPermissionDescriptor : PermissionDescriptor {
  boolean sysex = false;
};

dictionary DevicePermissionDescriptor : PermissionDescriptor {
  DOMString deviceId;
};
