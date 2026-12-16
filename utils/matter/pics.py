#!/usr/bin/env python3
"""PICS for the certification tests (certify.py), from what the device under
test serves: a file per endpoint, ep<N>.txt in $PICS_OUT, each cluster's
server, attribute, command and feature codes, as the data model of the
device's SpecificationVersion names them. Run as a Matter test script, which
also commissions the device when given the commissioning arguments.
"""

import os
from types import SimpleNamespace

from matter.testing.basic_composition import BasicCompositionTests
from matter.testing.decorators import async_test_body
from matter.testing.pics import generate_device_element_pics_from_device_wildcard
from matter.testing.runner import default_matter_test_main


class Pics(BasicCompositionTests):
    @async_test_body
    async def setup_class(self):
        super().setup_class()
        await self.setup_class_helper(allow_pase=False)
        self.build_spec_xmls()

    @async_test_body
    async def test_Pics(self):
        wildcard = SimpleNamespace(tlvAttributes=self.endpoints_tlv, attributes=self.endpoints)
        pics, problems = generate_device_element_pics_from_device_wildcard(wildcard, self.xml_clusters)
        out = os.environ["PICS_OUT"]
        os.makedirs(out, exist_ok=True)
        for endpoint, codes in pics.items():
            with open(os.path.join(out, f"ep{endpoint}.txt"), "w") as f:
                f.write("".join(f"{code}=1\n" for code in sorted(codes)))
        for problem in problems:
            print(problem)


if __name__ == "__main__":
    default_matter_test_main()
