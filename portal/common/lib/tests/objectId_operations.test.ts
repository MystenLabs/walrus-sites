// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

import { describe, expect, test } from "vitest";
import { subdomainToObjectId, HEXtoBase36, Base36toHex } from "@lib/objectId_operations";

// Test cases for subdomainToObjectId
const subdomainToObjectIdTestCases: [string, string | null][] = [
    [
        "29gjzk8yjl1v7zm2etee1siyzaqfj9jaru5ufs6yyh1yqsgun2",
        // Example Base36 subdomain
        "0x5ac988828a0c9842d91e6d5bdd9552ec9fcdddf11c56bf82dff6d5566685a31e",
    ],
    ["invalidsubdomain", null], // Invalid subdomain that doesn't map to a valid object ID
];

describe("subdomainToObjectId", () => {
    subdomainToObjectIdTestCases.forEach(([input, expected]) => {
        test(`Converting subdomain ${input} should return ${expected ? expected : "null"}`, () => {
            const result = subdomainToObjectId(input);
            expect(result).toEqual(expected);
        });
    });
});

// Test cases for HEXtoBase36 and Base36toHex
const HEXtoBase36TestCases: [string, string][] = [
    [
        "0x5ac988828a0c9842d91e6d5bdd9552ec9fcdddf11c56bf82dff6d5566685a31e",
        "29gjzk8yjl1v7zm2etee1siyzaqfj9jaru5ufs6yyh1yqsgun2",
    ], // Valid HEX to Base36
    ["0x01", "1"], // Minimal HEX to Base36
];

describe("HEXtoBase36 and Base36toHex", () => {
    HEXtoBase36TestCases.forEach(([hexInput, base36Expected]) => {
        test(`Converting HEX ${hexInput} to Base36 should return ${base36Expected}`, () => {
            const result = HEXtoBase36(hexInput);
            expect(result).toBe(base36Expected);
        });

        test(`Converting Base36 ${base36Expected} back to HEX should return ${hexInput}`, () => {
            const result = Base36toHex(base36Expected);
            expect(result).toBe(hexInput);
        });
    });
});

// Gateways such as eth.limo build the `{base36}.{host}` hostname from the raw 32-byte object ID
// with `base-x`, which keeps leading zero bytes as leading `0`s. A numeric (BigInt) conversion
// would drop them and break about 1 in 256 object IDs.
describe("Base36 hostnames for 32-byte object IDs", () => {
    test("keeps leading zero bytes", () => {
        const leadingZeroObjectId =
            "0x00005ac988828a0c9842d91e6d5bdd9552ec9fcdddf11c56bf82dff6d5566685";
        const encoded = HEXtoBase36(leadingZeroObjectId);
        expect(encoded.startsWith("00")).toBe(true);
        expect(Base36toHex(encoded)).toBe(leadingZeroObjectId);
        expect(subdomainToObjectId(encoded)).toBe(leadingZeroObjectId);
    });
});
