#!/usr/bin/env python3
"""Runs connectedhomeip's Matter certification tests against nestlocal.

Inside the Matter test image (utils/ci/matter/Dockerfile), on a network
giving the container an IPv6 link-local address, which nestlocal announces
from:

    docker network create --ipv6 matter
    docker run --rm --network matter -v "$PWD:$PWD" -w "$PWD" \\
        unfr0zen/unfr0zen-matter:TAG python3 utils/matter/certify.py

nestlocal (built here unless --nestlocal names one) serves utils/matter/unit.json,
a unit that heats, cools and has a fan, as the device under test. The
controller commissions it on-network, takes PICS from what it serves
(pics.py) and runs TESTS. The results go to OUT (.work/matter-tests):
results/junit.xml, a test case per test and per problem a conformance test found,
and each test's log. A known deviation (KNOWN), and a warning, is a skipped
case; anything else failing fails the run.
"""

import argparse
import glob
import os
import re
import shutil
import subprocess
import sys
import time
import xml.etree.ElementTree as ET

import yaml

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
CHIP_TESTS = "/chip/src/python_testing"
PAA = "/chip/credentials/development/paa-root-certs"
SERIAL = "09AA01AC00000TST"
PASSCODE, DISCRIMINATOR = "20202021", "3840"
REQUESTS = "/var/run/unfr0zen"
# The fixture's endpoints: the thermostat and a switch (Auto-Schedule).
THERMOSTAT, SWITCH = 1, 10

# Test script and the endpoint whose PICS it takes (None: the whole node).
TESTS = [
    ("TC_DeviceBasicComposition", None),
    ("TC_DeviceConformance", None),
    ("TC_BINFO_2_1", None),
    ("TC_DGGEN_2_4", None),
    ("TC_DGSW_2_1", 0),
    ("TC_TSTAT_2_2", THERMOSTAT),
    ("TC_TSTAT_4_2", THERMOSTAT),
    ("TC_OO_2_7", SWITCH),
    ("TC_G_2_2", SWITCH),
    ("TC_S_2_3", SWITCH),
]

# Seconds a test script may run.
TIMEOUT = 1800


def rounded(text):
    """Step 2a read back a setpoint rounded to the unit's 0.5 °C step: a
    multiple of 50 (hundredths of a degree) within 50 of the value written."""
    m = re.fullmatch(r"step 2a: (\d+) != (\d+)", text)
    return bool(m) and int(m[1]) % 50 == 0 and abs(int(m[1]) - int(m[2])) < 50


def outside_eco_range(text):
    """The unit refused an eco setpoint outside its ranges: heating above
    21 °C or cooling below 24 °C."""
    m = re.search(
        r"<Status\.ConstraintError: \d+> != <Status\.Success: 0> .*"
        r"\.Unoccupied(Heating|Cooling)Setpoint\(value=([\d.]+)\)",
        text,
    )
    return bool(m) and (float(m[2]) > 2100 if m[1] == "Heating" else float(m[2]) < 2400)


# Known deviations: (test script, what fails, why). What fails is a regular
# expression over a conformance problem ("IDM-10.5 ... problem") or a failed
# test's step and details ("step 2a: ..."), or a function taking that text.
KNOWN = [
    (
        "TC_BINFO_2_1",
        r"ManufacturingDate should not be before the first Matter release date",
        "ManufacturingDate is the unit's own, made before Matter",
    ),
    (
        "TC_DeviceConformance",
        r"^IDM-10\.5 .*Endpoint: 1,.*RelativeHumidityMeasurement.*Extra cluster",
        "Relative Humidity stays on the thermostat's endpoint, where Home Assistant's climate entity reads it",
    ),
    (
        "TC_TSTAT_2_2",
        rounded,
        "setpoints are rounded to the unit's steps (0.5 °C, 1 °F)",
    ),
    (
        "TC_TSTAT_2_2",
        r"^step 5c: <Status\.ConstraintError: \d+> != <Status\.Success: 0> .*\.UnoccupiedHeatingSetpoint\(",
        "the unit holds no eco heating above 21 °C",
    ),
    (
        "TC_TSTAT_4_2",
        outside_eco_range,
        "the eco temperatures stay within the unit's ranges: heating 9-21 °C, cooling 24-32 °C",
    ),
    (
        "TC_G_2_2",
        r"^step 7a: .*GroupKeyMap attribute write failed",
        "rs-matter caps GroupKeyMap at MaxGroupsPerFabric entries",
    ),
    (
        "TC_S_2_3",
        r"^step 5b: .*RecallScene",
        "rs-matter does not accept privacy-encoded group messages, which the CHIP controller sends",
    ),
]


def log(message):
    print(message, flush=True)


def wait_for(path, pattern, seconds):
    """Until the file at path has a line matching pattern."""
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if os.path.exists(path):
            with open(path, errors="replace") as f:
                if re.search(pattern, f.read(), re.MULTILINE):
                    return
        time.sleep(0.5)
    raise SystemExit(f"nestlocal: no {pattern!r} in {path} after {seconds} s")


def build():
    target = os.path.join(ROOT, ".work", "matter-target")
    subprocess.run(
        ["cargo", "build", "--locked", "-p", "nestlocal", "--bin", "nestlocal", "--target-dir", target],
        cwd=ROOT,
        check=True,
    )
    return os.path.join(target, "debug", "nestlocal")


def start(nestlocal, run):
    shutil.copy(os.path.join(ROOT, "utils", "matter", "unit.json"), os.path.join(run, "state.json"))
    key, cert = os.path.join(run, "key.pem"), os.path.join(run, "cert.pem")
    subprocess.run(
        ["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes"]
        + ["-keyout", key, "-out", cert, "-days", "2", "-subj", "/CN=nestlocal"],
        check=True,
        capture_output=True,
    )
    path = lambda name: os.path.join(run, name)  # noqa: E731
    args = [
        nestlocal, "-matter", "-serial", SERIAL, "-matter-passcode", PASSCODE,
        "-matter-discriminator", DISCRIMINATOR, "-state", path("state.json"),
        "-matter-store", path("matter"), "-listen", "127.0.0.1:8443", "-cert", cert, "-key", key,
        "-settings", path("settings.config"), "-ntp-server", "", "-wake-iface", "",
        "-releases", "http://127.0.0.1:9/", "-update-store", path("update.json"),
        "-ha-store", path("ha.json"), "-sensors", path("sensors.json"),
        "-external-temperature-store", path("sensor.json"), "-time-zone-store", path("time-zone"),
        "-temperature-rounding-store", path("temperature-rounding"),
    ]  # fmt: skip
    out = path("nestlocal.log")
    process = subprocess.Popen(args, stdout=open(out, "w"), stderr=subprocess.STDOUT)
    wait_for(out, r"matter: announcing on ", 60)
    # A window, as the unit's settings menu opens one.
    os.makedirs(REQUESTS, exist_ok=True)
    open(os.path.join(REQUESTS, "matter.request"), "w").close()
    wait_for(out, r"matter: open for commissioning", 30)
    return process


def chip(script, args, out, logs, timeout=TIMEOUT):
    """Runs a test script, its output to out; its exit status."""
    with open(out, "w") as f:
        try:
            return subprocess.run(
                [sys.executable, os.path.join(CHIP_TESTS, f"{script}.py")]
                + args
                + ["--paa-trust-store-path", PAA, "--logs-path", logs],
                cwd=CHIP_TESTS,
                stdout=f,
                stderr=subprocess.STDOUT,
                timeout=timeout,
            ).returncode
        except subprocess.TimeoutExpired:
            f.write(f"\ncertify.py: timed out after {timeout} s\n")
            return None


def records(logs):
    """The test records mobly summarised under logs."""
    found = []
    # Once each: mobly links its latest run beside it.
    summaries = {os.path.realpath(p) for p in glob.glob(os.path.join(logs, "**", "test_summary.yaml"), recursive=True)}
    for summary in sorted(summaries):
        with open(summary) as f:
            for doc in yaml.safe_load_all(f):
                if isinstance(doc, dict) and doc.get("Type") == "Record":
                    found.append(doc)
    return found


def failing_step(output, test):
    """The last step test logged before it ended."""
    started = output.find(f"[Test] {test}")
    steps = re.findall(r"\*\*\*\*\* Test Step (\S+) :", output[started if started >= 0 else 0 :])
    return steps[-1] if steps else "?"


def problems(output):
    """The problems a conformance test listed: (severity, text)."""
    found = []
    section = output.split("Problems found:", 1)
    if len(section) < 2:
        return found
    lines = [re.sub(r"^\[MatterTest\] \S+ \S+ \w+ ", "", line) for line in section[1].splitlines()]
    block = None
    for line in lines + ["Problem: END"]:
        head = re.match(r"\s*Problem: (\w+)", line)
        if head:
            if block:
                fields = dict(re.findall(r"^\s*(test_name|problem): (.*)$", "\n".join(block[1]), re.MULTILINE))
                location = " ".join(
                    part.strip()
                    for part in block[1]
                    if re.match(r"\s+(Endpoint|Cluster|Attribute|Command|DeviceType)", part)
                )
                found.append(
                    (block[0], f"{fields.get('test_name', '?')} {location} {fields.get('problem', '')}".strip())
                )
            block = (head.group(1), [])
        elif block:
            block[1].append(line)
    return found


def known(script, text):
    for s, match, why in KNOWN:
        if s == script and (match(text) if callable(match) else re.search(match, text)):
            return why
    return None


def run_failure(status, recorded):
    """What fails a script's run besides its records, or None: a timeout
    (status None), no records, a signal (negative status), or a failing
    status with no failed record, as when it crashed between tests."""
    if status is None:
        return f"timed out after {TIMEOUT} s"
    if not recorded:
        return f"no results (exit {status})"
    if status < 0 or (status and not any(r.get("Result") in ("FAIL", "ERROR") for r in recorded)):
        return f"exited {status}"
    return None


def case(suite, classname, name, failure=None, skipped=None, output=None):
    tc = ET.SubElement(suite, "testcase", classname=classname, name=name)
    if failure is not None:
        ET.SubElement(tc, "failure", message=failure[:500]).text = failure
    if skipped is not None:
        ET.SubElement(tc, "skipped", message=skipped[:500])
    if output:
        ET.SubElement(tc, "system-out").text = output
    return failure is not None


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--nestlocal", help="the nestlocal to test (default: build one)")
    parser.add_argument("--out", default=os.path.join(ROOT, ".work", "matter-tests"))
    parser.add_argument("--only", nargs="*", help="these test scripts alone")
    parser.add_argument("--shard", default="1/1", help="I/N: every Nth script from the Ith")
    options = parser.parse_args()
    if os.path.exists(options.out):
        raise SystemExit(f"{options.out} exists: give another --out")
    logs = os.path.join(options.out, "logs")
    os.makedirs(logs)
    nestlocal = options.nestlocal or build()
    shard, shards = map(int, options.shard.split("/"))
    tests = [t for t in TESTS if not options.only or t[0] in options.only][shard - 1 :: shards]
    root = ET.Element("testsuites")
    failed = 0
    try:
        for script, endpoint in tests:
            log(f"{script}...")
            # A device of its own for each script, as CHIP's CI resets the
            # device between them: nothing an earlier one left, such as its
            # subscriptions, reaches the next.
            run = os.path.join(options.out, "run", script)
            os.makedirs(run)
            process = start(nestlocal, run)
            try:
                storage = ["--storage-path", os.path.join(run, "admin.json")]
                os.environ["PICS_OUT"] = os.path.join(run, "pics")
                commission = os.path.join(logs, f"{script}-commission.log")
                status = chip(
                    os.path.join(ROOT, "utils", "matter", "pics"),
                    storage + ["--commissioning-method", "on-network", "--passcode", PASSCODE]
                    + ["--discriminator", DISCRIMINATOR],
                    commission,
                    os.path.join(logs, f"{script}-commission"),
                    timeout=300,
                )  # fmt: skip
                if status != 0:
                    raise SystemExit(f"commissioning failed: see {commission}")
                args = list(storage)
                if endpoint is not None:
                    args += ["--endpoint", str(endpoint), "--PICS", os.path.join(run, "pics", f"ep{endpoint}.txt")]
                out = os.path.join(logs, f"{script}.log")
                status = chip(script, args, out, os.path.join(logs, script))
            finally:
                process.terminate()
                process.wait(timeout=10)
            with open(out, errors="replace") as f:
                output = f.read()
            suite = ET.SubElement(root, "testsuite", name=script)
            found = problems(output)
            unknown_errors = False
            for severity, text in found:
                why = known(script, text)
                if severity == "ERROR" and not why:
                    unknown_errors = True
                    failed += case(suite, f"{script}.problems", text, failure=text)
                    log(f"  error: {text}")
                elif severity == "ERROR":
                    case(suite, f"{script}.problems", text, skipped=f"known deviation: {why}")
                    log(f"  known: {text}")
                else:
                    case(suite, f"{script}.problems", text, skipped=f"warning: {text}")
                    log(f"  warning: {text}")
            recorded = records(os.path.join(logs, script))
            ended = run_failure(status, recorded)
            if ended:
                failed += case(suite, script, script, failure=ended, output=output[-20000:])
                log(f"  error: {ended}")
            for record in recorded:
                name, result = record.get("Test Name", "?"), record.get("Result", "?")
                if result == "PASS":
                    case(suite, script, name)
                    continue
                if result == "SKIP":
                    case(suite, script, name, skipped=str(record.get("Details", "")))
                    continue
                failure = f"step {failing_step(output, name)}: {record.get('Details', '')}"
                why = known(script, failure)
                if not why and found and not unknown_errors and "conformance" in failure:
                    why = "every problem it found is a known deviation"
                if why:
                    case(suite, script, name, skipped=f"known deviation: {why}: {failure}")
                    log(f"  known: {name}: {failure}")
                else:
                    failed += case(suite, script, name, failure=f"{result}: {failure}", output=output[-20000:])
                    log(f"  error: {name}: {result}: {failure}")
    finally:
        ET.indent(root)
        # A directory of its own, for CI to collect: the devices' stores in
        # run/ are nestlocal's, which keeps them from other users.
        results = os.path.join(options.out, "results")
        os.makedirs(results, exist_ok=True)
        ET.ElementTree(root).write(os.path.join(results, "junit.xml"), encoding="utf-8", xml_declaration=True)
    log(f"{failed} unexpected failure(s); results in {options.out}")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
