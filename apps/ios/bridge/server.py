"""One local thermostat, reachable by paired phones through pinned HTTPS."""

import argparse
import asyncio
import hashlib
import ipaddress
import json
import os
import re
import secrets
import ssl
import subprocess
import time
from pathlib import Path

import paho.mqtt.client as mqtt
import segno
from aiohttp import web

FIELDS = """
mode action target preset current_temperature current_humidity temperature_scale
battery_level current_version local_ip rssi opentherm_hot_water_target
""".split()
WATER = "opentherm_hot_water_target"


class Thermostat:
    def __init__(self, client, serial, name):
        self.client = client
        self.prefix = f"nestlocal/{serial}/"
        self.name = name
        self.topics = {}
        self.changed = asyncio.Event()
        self.lock = asyncio.Lock()

    def receive(self, topic, payload):
        if topic is None:
            # A broker disconnect invalidates both availability and cached readings.
            self.topics.clear()
        else:
            key = topic.removeprefix(self.prefix)
            try:
                value = json.loads(payload) if key.endswith("state") else payload.decode()
                if key.endswith("state") and not isinstance(value, dict):
                    raise ValueError
                self.topics[key] = value
            except (ValueError, UnicodeError):
                self.topics.pop(key, None)
        self.changed.set()

    def snapshot(self):
        state = self.topics.get("state", {})
        if self.topics.get("availability") != "online" or not state.get("mode") or not state.get("preset"):
            raise web.HTTPServiceUnavailable()
        result = {k: state.get(k) for k in FIELDS}
        result["name"] = self.name
        if self.topics.get("opentherm/availability") == "online" and self.topics.get("opentherm/state"):
            for key in ("hot_water_temperature", "hot_water_min_setpoint", "hot_water_max_setpoint"):
                result[key] = self.topics["opentherm/state"].get(key)
        else:
            result[WATER] = None
        return result

    def validate(self, key, value):
        state = self.snapshot()
        if key == "preset" and value in ("eco", "none") or key == "mode" and value in ("off", "heat", "cool"):
            return value
        if key in ("target", WATER) and isinstance(value, str) and re.fullmatch(r"[0-9]{1,3}(?:\.[05])?", value):
            number = float(value)
            if (
                key == "target"
                and state["mode"] in ("heat", "cool")
                and state["preset"] == "none"
                and 4.5 <= number <= 35
            ):
                return number
            if key == WATER and state[WATER] is not None and number.is_integer():
                if (state["hot_water_min_setpoint"] or 40) <= number <= (state["hot_water_max_setpoint"] or 65):
                    return int(number)
        raise web.HTTPBadRequest()

    async def write(self, key, value):
        if self.lock.locked():
            raise web.HTTPConflict()
        async with self.lock:
            wanted = self.validate(key, value)
            result = self.client.publish(self.prefix + "set/" + key, str(wanted), qos=0, retain=False)
            if result.rc != mqtt.MQTT_ERR_SUCCESS:
                raise web.HTTPServiceUnavailable()
            # MQTT publish success only means the client accepted the message.
            # Like the native API, confirm the value from thermostat state.
            try:
                async with asyncio.timeout(7):
                    while True:
                        self.changed.clear()
                        state = self.snapshot()
                        actual = state[key]
                        if actual == wanted or (
                            key == "target"
                            and state["temperature_scale"] == "F"
                            and actual is not None
                            and abs(actual - wanted) < 0.29
                        ):
                            return state
                        await self.changed.wait()
            except TimeoutError as exc:
                raise web.HTTPConflict() from exc


def api(device, folder, pairing):
    expires = time.monotonic() + 300
    phones = folder / "phones"

    def digest(token):
        return hashlib.sha256(token.encode()).hexdigest()

    async def pair(request):
        nonlocal pairing
        if not request.remote or not ipaddress.ip_address(request.remote).is_private:
            raise web.HTTPUnauthorized()
        if (
            not pairing
            or time.monotonic() > expires
            or not secrets.compare_digest(request.headers.get("Authorization", ""), "Bearer " + pairing)
        ):
            raise web.HTTPUnauthorized()
        pairing = None
        token = secrets.token_hex(32)
        with phones.open("a") as out:
            print(digest(token), file=out)
        return web.json_response({"token": token})

    async def state(request):
        auth = request.headers.get("Authorization", "")
        if (
            not auth.startswith("Bearer ")
            or not phones.exists()
            or digest(auth[7:]) not in phones.read_text().splitlines()
        ):
            raise web.HTTPUnauthorized()
        if request.method == "GET":
            return web.json_response(device.snapshot())
        try:
            body = await request.json()
        except ValueError as exc:
            raise web.HTTPBadRequest() from exc
        if not isinstance(body, dict) or len(body) != 1:
            raise web.HTTPBadRequest()
        return web.json_response(await device.write(*next(iter(body.items()))))

    app = web.Application(client_max_size=1024)
    app.router.add_post("/api/v1/pair", pair)
    app.router.add_get("/api/v1/state", state, allow_head=False)
    app.router.add_put("/api/v1/state", state)
    return app


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host", required=True, type=ipaddress.IPv4Address)
    parser.add_argument("--serial", required=True)
    parser.add_argument("--name", default="Nest Thermostat")
    parser.add_argument("--broker", default="127.0.0.1")
    parser.add_argument("--port", type=int)
    parser.add_argument("--tls", action="store_true")
    parser.add_argument("--pair", action="store_true")
    args = parser.parse_args()
    if not re.fullmatch("[a-zA-Z0-9_-]+", args.serial):
        parser.error("Invalid serial")
    if not any(args.host in ipaddress.ip_network(net) for net in ("192.168.0.0/16", "10.0.0.0/8", "172.16.0.0/12")):
        parser.error("Use a private LAN address")
    os.umask(0o077)
    folder = Path.home() / ".unfr0zen-ios" / args.serial
    folder.mkdir(parents=True, exist_ok=True)
    cert, key = folder / "cert.pem", folder / "key.pem"
    if not cert.exists():
        subprocess.run(
            [
                "openssl",
                "req",
                "-x509",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-days",
                "3650",
                "-subj",
                "/CN=unfr0zen",
                "-keyout",
                key,
                "-out",
                cert,
            ],
            check=True,
        )
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.load_cert_chain(cert, key)
    pairing = None
    if args.pair:
        pairing = secrets.token_hex(32)
        pin = hashlib.sha256(ssl.PEM_cert_to_DER_cert(cert.read_text())).hexdigest()
        print("Scan once within five minutes")
        segno.make_qr(f"unfr0zen://pair?host={args.host}&pin={pin}&token={pairing}").terminal(compact=True)

    client = mqtt.Client(mqtt.CallbackAPIVersion.VERSION2)
    if args.tls:
        client.tls_set()
    if "MQTT_USER" in os.environ:
        client.username_pw_set(os.environ["MQTT_USER"], os.environ.get("MQTT_PASSWORD"))
    device = Thermostat(client, args.serial, args.name)
    app = api(device, folder, pairing)

    async def broker(app):
        loop = asyncio.get_running_loop()

        def connected(client, userdata, flags, reason, properties):
            if not reason.is_failure:
                client.subscribe(
                    [
                        (device.prefix + t, 0)
                        for t in ("availability", "state", "opentherm/state", "opentherm/availability")
                    ]
                )

        client.on_connect = connected
        client.on_message = lambda c, u, m: loop.call_soon_threadsafe(device.receive, m.topic, m.payload)
        client.on_disconnect = lambda *_: loop.call_soon_threadsafe(device.receive, None, None)
        client.connect_async(args.broker, args.port or (8883 if args.tls else 1883))
        client.loop_start()
        yield
        client.disconnect()
        client.loop_stop()

    app.cleanup_ctx.append(broker)
    web.run_app(app, host=str(args.host), port=8443, ssl_context=tls, access_log=None)


if __name__ == "__main__":
    main()
