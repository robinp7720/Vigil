#!/usr/bin/env python3
"""A small NetworkManager for tests. Run it on a private bus only.

Requires python-dbus and python-gobject. The bus comes from
DBUS_SYSTEM_BUS_ADDRESS. Secured networks accept the password
"correct-password"; connecting to "Slow" never finishes.
"""
import itertools
import os
import sys

import dbus
import dbus.mainloop.glib
import dbus.service
from gi.repository import GLib

NM = "org.freedesktop.NetworkManager"
ROOT = "/org/freedesktop/NetworkManager"
PROPERTIES = "org.freedesktop.DBus.Properties"
PASSWORD = "correct-password"
NONE = dbus.ObjectPath("/")
PSK, EAP = 0x188, 0x288
SECRETS = [("802-1x", "password"), ("802-11-wireless-security", "psk")]

if "DBUS_SYSTEM_BUS_ADDRESS" not in os.environ:
    sys.exit("Refusing to run on the real system bus")
dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
bus = dbus.SystemBus()
objects = {}
ids = itertools.count(1)


class Object(dbus.service.Object):
    def __init__(self, path, **interfaces):
        super().__init__(bus, path)
        self.path = dbus.ObjectPath(path)
        self.interfaces = {NM + name.replace("_", "."): value
                           for name, value in interfaces.items()}
        objects[path] = self

    def set(self, interface, **values):
        self.interfaces[NM + interface].update(values)
        self.PropertiesChanged(NM + interface, values, [])

    def drop(self):
        objects.pop(str(self.path), None)
        self.remove_from_connection()

    @dbus.service.signal(PROPERTIES, signature="sa{sv}as")
    def PropertiesChanged(self, interface, changed, invalidated):
        pass


class Profile(Object):
    def __init__(self, settings, saved=True):
        self.settings = settings
        self.saved = saved
        super().__init__(f"{ROOT}/Settings/{next(ids)}", _Settings_Connection={
            "VersionId": dbus.UInt64(1), "Unsaved": not saved})
        self.settings["connection"].setdefault("uuid", f"uuid-{self.path.split('/')[-1]}")

    def secret(self):
        for section, key in SECRETS:
            if section in self.settings:
                return str(self.settings[section].get(key, ""))
        return None

    @dbus.service.method(NM + ".Settings.Connection", out_signature="a{sa{sv}}")
    def GetSettings(self):
        return {section: dbus.Dictionary(
                    {key: value for key, value in values.items()
                     if key not in ("psk", "password")}, signature="sv")
                for section, values in self.settings.items()}

    @dbus.service.method(NM + ".Settings.Connection",
                         in_signature="a{sa{sv}}ua{sv}", out_signature="a{sv}")
    def Update2(self, settings, flags, args):
        # Like NetworkManager, keep the secrets if the update has none.
        if not any(key in values for values in settings.values() for key in ("psk", "password")):
            for section, key in SECRETS:
                if key in self.settings.get(section, {}):
                    settings[section][key] = self.settings[section][key]
        self.settings = settings
        version = self.interfaces[NM + ".Settings.Connection"]["VersionId"]
        self.set(".Settings.Connection", VersionId=dbus.UInt64(version + 1))
        return {}

    @dbus.service.method(NM + ".Settings.Connection")
    def Save(self):
        self.saved = True
        self.set(".Settings.Connection", Unsaved=False)

    @dbus.service.method(NM + ".Settings.Connection")
    def Delete(self):
        for active in [item for item in objects.values()
                       if isinstance(item, Active) and item.profile is self]:
            active.end(11)
        self.drop()
        manager.set("", ActiveConnections=manager.active())


class Active(Object):
    def __init__(self, profile, devices, point):
        self.profile = profile
        connection = profile.settings["connection"]
        super().__init__(f"{ROOT}/ActiveConnection/{next(ids)}", _Connection_Active={
            "Uuid": connection["uuid"], "Id": connection["id"], "Type": connection["type"],
            "State": dbus.UInt32(1), "SpecificObject": point,
            "Devices": dbus.Array(devices, signature="o")})

    @dbus.service.signal(NM + ".Connection.Active", signature="uu")
    def StateChanged(self, state, reason):
        pass

    def change(self, state, reason):
        self.set(".Connection.Active", State=dbus.UInt32(state))
        self.StateChanged(state, reason)

    def end(self, reason):
        if str(self.path) not in objects:
            return
        self.change(4, reason)
        self.drop()
        if radio.active is self:
            radio.active = None
        manager.set("", ActiveConnections=manager.active(), PrimaryConnection=manager.primary())

    def complete(self):
        if str(self.path) not in objects:
            return
        if self.profile.settings["connection"]["id"] == "Slow":
            return
        if self.profile.secret() not in (None, PASSWORD):
            radio.StateChanged(120, 60, 7)
            self.end(3)
            return
        self.change(2, 1)
        manager.set("", PrimaryConnection=manager.primary(), Connectivity=dbus.UInt32(4))


class Radio(Object):
    active = None

    def __init__(self, points):
        super().__init__(f"{ROOT}/Devices/1", _Device={
            "DeviceType": dbus.UInt32(2), "Interface": "wlan0", "ActiveConnection": NONE},
            _Device_Wireless={"LastScan": dbus.Int64(1), "AccessPoints": dbus.Array(
                [point.path for point in points], signature="o")})

    @dbus.service.signal(NM + ".Device", signature="uuu")
    def StateChanged(self, new, old, reason):
        pass

    @dbus.service.method(NM + ".Device")
    def Disconnect(self):
        if self.active:
            self.StateChanged(110, 100, 39)
            self.active.end(2)

    @dbus.service.method(NM + ".Device.Wireless", in_signature="a{sv}")
    def RequestScan(self, options):
        GLib.timeout_add(400, lambda: self.set(".Device.Wireless", LastScan=dbus.Int64(
            self.interfaces[NM + ".Device.Wireless"]["LastScan"] + 1)))


class Manager(Object):
    def __init__(self):
        super().__init__(ROOT, **{"": {
            "Connectivity": dbus.UInt32(1), "WirelessEnabled": True,
            "PrimaryConnection": NONE,
            "ActiveConnections": dbus.Array([], signature="o")}})

    def active(self):
        return dbus.Array([item.path for item in objects.values() if isinstance(item, Active)],
                          signature="o")

    def primary(self):
        return radio.active.path if radio.active else NONE

    def activate(self, profile, wifi, point):
        if wifi:
            if radio.active:
                radio.StateChanged(110, 100, 60)
                radio.active.end(3)
        active = Active(profile, [radio.path] if wifi else [], point)
        if wifi:
            radio.active = active
        self.set("", ActiveConnections=self.active())
        GLib.timeout_add(600, active.complete)
        return active.path

    @dbus.service.method(NM, in_signature="a{sa{sv}}ooa{sv}", out_signature="ooa{sv}")
    def AddAndActivateConnection2(self, settings, device, point, options):
        if options.get("persist") != "memory":
            raise dbus.DBusException("expected an in-memory profile", name=NM + ".Failed")
        profile = Profile(settings, saved=False)
        return profile.path, self.activate(profile, True, point), dbus.Dictionary(signature="sv")

    @dbus.service.method(NM, in_signature="ooo", out_signature="o")
    def ActivateConnection(self, profile, device, point):
        profile = objects[str(profile)]
        wifi = profile.settings["connection"]["type"] == "802-11-wireless"
        if wifi:
            ssid = bytes(profile.settings["802-11-wireless"]["ssid"])
            point = next(item.path for item in points
                         if bytes(item.interfaces[NM + ".AccessPoint"]["Ssid"]) == ssid)
        return self.activate(profile, wifi, point)

    @dbus.service.method(NM, in_signature="o")
    def DeactivateConnection(self, active):
        if str(active) not in objects:
            raise dbus.DBusException("not active", name=NM + ".ConnectionNotActive")
        objects[str(active)].end(2)

    @dbus.service.method("me.robindecker.Vigil.Test", out_signature="a{ss}")
    def Profiles(self):
        return dbus.Dictionary({
            str(item.settings["connection"]["id"]):
                f"{'disk' if item.saved else 'memory'}:{item.secret()}:"
                f"{bool(item.settings['connection'].get('autoconnect', True))}"
            for item in objects.values() if isinstance(item, Profile)}, signature="ss")


class Objects(dbus.service.Object):
    @dbus.service.method("org.freedesktop.DBus.ObjectManager", out_signature="a{oa{sa{sv}}}")
    def GetManagedObjects(self):
        return {item.path: {name: dbus.Dictionary(values, signature="sv")
                            for name, values in item.interfaces.items()}
                for item in objects.values()}


def point(ssid, rsn, strength):
    return Object(f"{ROOT}/AccessPoint/{next(ids)}", _AccessPoint={
        "Ssid": dbus.ByteArray(ssid.encode()), "Mode": dbus.UInt32(2),
        "Flags": dbus.UInt32(bool(rsn)), "WpaFlags": dbus.UInt32(0),
        "RsnFlags": dbus.UInt32(rsn), "Strength": dbus.Byte(strength)})


def wifi_profile(ssid, psk):
    return Profile({
        "connection": {"id": ssid, "type": "802-11-wireless", "timestamp": dbus.UInt64(5)},
        "802-11-wireless": {"ssid": dbus.ByteArray(ssid.encode()), "mode": "infrastructure"},
        "802-11-wireless-security": {"key-mgmt": "wpa-psk", "psk": psk}})


points = [point("Home", PSK, 88), point("Home", PSK, 40), point("Office", PSK, 61),
          point("eduroam", EAP, 72), point("Cafe Central", 0, 45), point("Slow", PSK, 35),
          point("Neighbour", 0x488, 20), point("", PSK, 50)]
radio = Radio(points)
manager = Manager()
home = wifi_profile("Home", PASSWORD)
wifi_profile("Office", "an-old-password")
wifi_profile("Cabin", PASSWORD)
Profile({"connection": {"id": "Work VPN", "type": "wireguard"}})
Objects(bus, "/org/freedesktop")
manager.activate(home, True, points[0].path)
name = dbus.service.BusName(NM, bus)
print("ready", flush=True)
GLib.MainLoop().run()
