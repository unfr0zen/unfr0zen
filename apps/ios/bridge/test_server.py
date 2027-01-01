import asyncio
import json
import tempfile
from pathlib import Path
from unittest.mock import Mock, patch

from aiohttp.test_utils import AioHTTPTestCase
from server import WATER, Thermostat, api


class TestServer(AioHTTPTestCase):
    async def get_application(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        broker = Mock()
        broker.publish.return_value.rc = 0
        self.device = Thermostat(broker, "ABC", "Test")
        self.device.receive("nestlocal/ABC/availability", b"online")
        self.update(20)
        return api(self.device, Path(folder.name), "single-use")

    def update(self, target):
        state = {"mode": "heat", "action": "heating", "target": target, "preset": "none", WATER: 60, "secret": "omit"}
        self.device.receive("nestlocal/ABC/state", json.dumps(state).encode())

    async def pair(self):
        response = await self.client.post("/api/v1/pair", headers={"Authorization": "Bearer single-use"})
        self.assertEqual(response.status, 200)
        return {"Authorization": "Bearer " + (await response.json())["token"]}

    async def test_authorization_and_replay(self):
        self.assertEqual((await self.client.get("/api/v1/state")).status, 401)
        auth = await self.pair()
        replay = await self.client.post("/api/v1/pair", headers={"Authorization": "Bearer single-use"})
        self.assertEqual(replay.status, 401)
        state = await (await self.client.get("/api/v1/state", headers=auth)).json()
        self.assertNotIn("secret", state)
        self.assertEqual(state["action"], "heating")
        self.assertIsNone(state[WATER])

    async def test_invalid_changes_are_not_sent(self):
        auth = await self.pair()
        for body in [
            {"target": "36"},
            {"target": "20.1"},
            {"mode": "other"},
            {"target": "19", "mode": "heat"},
            {WATER: "60"},
            {"temperature_lock": "off"},
        ]:
            response = await self.client.put("/api/v1/state", json=body, headers=auth)
            self.assertEqual(response.status, 400)
        self.device.client.publish.assert_not_called()

    async def test_boiler_bounds_and_disconnect(self):
        self.device.receive("nestlocal/ABC/opentherm/availability", b"online")
        self.device.receive("nestlocal/ABC/opentherm/state", b'{"hot_water_max_setpoint":62}')
        self.assertEqual(self.device.validate(WATER, "61.0"), 61)
        auth = await self.pair()
        self.assertEqual((await self.client.put("/api/v1/state", headers=auth, json={WATER: "63"})).status, 400)
        self.device.receive(None, None)
        self.assertEqual((await self.client.get("/api/v1/state", headers=auth)).status, 503)

    async def test_confirmation(self):
        auth = await self.pair()

        def publish(*args, **kwargs):
            asyncio.get_running_loop().call_soon(self.update, 21.5)
            return Mock(rc=0)

        self.device.client.publish.side_effect = publish
        response = await self.client.put("/api/v1/state", headers=auth, json={"target": "21.5"})
        self.assertEqual((await response.json())["target"], 21.5)
        self.device.client.publish.assert_called_once_with("nestlocal/ABC/set/target", "21.5", qos=0, retain=False)

    async def test_unconfirmed_write(self):
        auth = await self.pair()
        timeout = asyncio.timeout
        with patch("server.asyncio.timeout", lambda _: timeout(0.01)):
            response = await self.client.put("/api/v1/state", headers=auth, json={"preset": "eco"})
        self.assertEqual(response.status, 409)
