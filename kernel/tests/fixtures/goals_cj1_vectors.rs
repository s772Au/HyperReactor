{
  "contract": "GOAL-CANON/1",
  "status": "PROPOSED R2 golden vectors; not product implementation",
  "algorithm": "CJ1 canonical per GOALS-SICSA-DESIGN-R119-R2.md; keys sorted UTF-8 bytes ascending; integer safe range; no normalization; H(domain,value)=SHA-256(UTF8(domain)||0x00||UTF8(CJ1(value)))",
  "vectors": [
    {
      "id": "empty_object",
      "value": {},
      "canonical_utf8": "{}",
      "sha256_by_domain": [
        {
          "domain": "test.goal-canon.v1",
          "hash": "ccff33bf3251df8679511e85223e82529bc7d2a53117d7c5e5701e071b0380e8"
        }
      ],
      "sha256": "ccff33bf3251df8679511e85223e82529bc7d2a53117d7c5e5701e071b0380e8"
    },
    {
      "id": "key_utf8_order_nonascii",
      "value": {
        "é": "accent",
        "z": "z",
        "a": "a",
        "😀": "emoji",
        "Z": "upper"
      },
      "canonical_utf8": "{\"Z\":\"upper\",\"a\":\"a\",\"z\":\"z\",\"é\":\"accent\",\"😀\":\"emoji\"}",
      "sha256_by_domain": [
        {
          "domain": "test.goal-canon.v1",
          "hash": "590fa645b90da07e9d8cb905247c5728c8cebb8b4e7cb9803b89cd941f3b797f"
        }
      ],
      "sha256": "590fa645b90da07e9d8cb905247c5728c8cebb8b4e7cb9803b89cd941f3b797f"
    },
    {
      "id": "array_order",
      "value": [
        3,
        1,
        2,
        0
      ],
      "canonical_utf8": "[3,1,2,0]",
      "sha256_by_domain": [
        {
          "domain": "test.goal-canon.v1",
          "hash": "d875fe26c717145bf99696390236a5f5cadd1182a415c15c887fd84eb9215c87"
        }
      ],
      "sha256": "d875fe26c717145bf99696390236a5f5cadd1182a415c15c887fd84eb9215c87"
    },
    {
      "id": "integers_safe_bounds",
      "value": [
        0,
        -9007199254740991,
        9007199254740991,
        -17
      ],
      "canonical_utf8": "[0,-9007199254740991,9007199254740991,-17]",
      "sha256_by_domain": [
        {
          "domain": "test.goal-canon.v1",
          "hash": "6996ba7f52bc094d573271bc106b47382f3603501a185e8c12acc5ec73622a6e"
        }
      ],
      "sha256": "6996ba7f52bc094d573271bc106b47382f3603501a185e8c12acc5ec73622a6e"
    },
    {
      "id": "string_controls_quotes_slash",
      "value": "quote\" backslash\\ slash/ tab\t nl\n nul\u0000",
      "canonical_utf8": "\"quote\\\" backslash\\\\ slash/ tab\\t nl\\n nul\\u0000\"",
      "sha256_by_domain": [
        {
          "domain": "test.goal-canon.v1",
          "hash": "23efce4754a059c0603967ae2086d088df25f3faef1a55cc21cf6336e955cf33"
        }
      ],
      "sha256": "23efce4754a059c0603967ae2086d088df25f3faef1a55cc21cf6336e955cf33"
    },
    {
      "id": "nonascii_and_line_separator",
      "value": "café 😀    ",
      "canonical_utf8": "\"café 😀    \"",
      "sha256_by_domain": [
        {
          "domain": "test.goal-canon.v1",
          "hash": "cffc1512edd61829d2a2a4631d76052b5b0683697fb81999d6897229e309f7a7"
        }
      ],
      "sha256": "cffc1512edd61829d2a2a4631d76052b5b0683697fb81999d6897229e309f7a7"
    },
    {
      "id": "same_bytes_different_domains",
      "value": {
        "a": 1
      },
      "domains": [
        "goal.definition.v1",
        "goal.evaluation_plan.v1"
      ],
      "canonical_utf8": "{\"a\":1}",
      "sha256_by_domain": [
        {
          "domain": "goal.definition.v1",
          "hash": "9d149b8103f2c196c9c408a25ffa872d5466001d38edb059f3e7f1604f5ae73a"
        },
        {
          "domain": "goal.evaluation_plan.v1",
          "hash": "01d9b8ab355c4d427455974c651f704afe3a090d4a4b8c5a3a438a27633972c4"
        }
      ]
    },
    {
      "id": "goal_definition_v1_sample_excluding_definition_hash",
      "domain": "goal.definition.v1",
      "value": {
        "record_type": "goal.definition.v1",
        "goal_id": "goal:demo-1",
        "version": 1,
        "parent_version": null,
        "lineage": {
          "parent_goal_id": null
        },
        "created_at_us": 10,
        "created_by": "operator:host",
        "origin": {
          "kind": "operator",
          "actor": "operator:host",
          "ref": null
        },
        "owner": "operator:host",
        "scope": {
          "namespace": "workspace:demo",
          "entries": [
            {
              "kind": "workspace",
              "id": "ws:demo"
            }
          ]
        },
        "objective": {
          "statement": "Complete a verified synthetic task",
          "deliverables": [
            {
              "id": "report",
              "description": "A verified report",
              "required": true
            }
          ]
        },
        "evaluation": {
          "plan_id": "plan-1",
          "plan_version": 1,
          "evaluator": {
            "kind": "operator"
          },
          "criteria": [
            {
              "id": "correctness",
              "statement": "Required deliverables pass",
              "required": true,
              "rule": {
                "kind": "operator_attest"
              },
              "evidence_requirements": {
                "min_refs": 1,
                "allowed_kinds": [
                  "operator_attestation"
                ],
                "allowed_trust": [
                  "operator_attested"
                ],
                "independent_of_candidate": false
              }
            }
          ],
          "acceptance_policy": {
            "mode": "operator_only",
            "auto_accept": false,
            "authorized_acceptors": [
              "operator:host"
            ],
            "require_all_required": true,
            "require_single_report": true
          },
          "plan_hash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        },
        "budget": {
          "max_iterations": 2,
          "max_active_wall_ms": 60000,
          "max_tokens": 10000,
          "max_attempts_per_iteration": 2,
          "max_concurrent_bindings": 1,
          "max_no_progress_iterations": 2
        },
        "stop_conditions": []
      },
      "canonical_utf8": "{\"budget\":{\"max_active_wall_ms\":60000,\"max_attempts_per_iteration\":2,\"max_concurrent_bindings\":1,\"max_iterations\":2,\"max_no_progress_iterations\":2,\"max_tokens\":10000},\"created_at_us\":10,\"created_by\":\"operator:host\",\"evaluation\":{\"acceptance_policy\":{\"authorized_acceptors\":[\"operator:host\"],\"auto_accept\":false,\"mode\":\"operator_only\",\"require_all_required\":true,\"require_single_report\":true},\"criteria\":[{\"evidence_requirements\":{\"allowed_kinds\":[\"operator_attestation\"],\"allowed_trust\":[\"operator_attested\"],\"independent_of_candidate\":false,\"min_refs\":1},\"id\":\"correctness\",\"required\":true,\"rule\":{\"kind\":\"operator_attest\"},\"statement\":\"Required deliverables pass\"}],\"evaluator\":{\"kind\":\"operator\"},\"plan_hash\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\"plan_id\":\"plan-1\",\"plan_version\":1},\"goal_id\":\"goal:demo-1\",\"lineage\":{\"parent_goal_id\":null},\"objective\":{\"deliverables\":[{\"description\":\"A verified report\",\"id\":\"report\",\"required\":true}],\"statement\":\"Complete a verified synthetic task\"},\"origin\":{\"actor\":\"operator:host\",\"kind\":\"operator\",\"ref\":null},\"owner\":\"operator:host\",\"parent_version\":null,\"record_type\":\"goal.definition.v1\",\"scope\":{\"entries\":[{\"id\":\"ws:demo\",\"kind\":\"workspace\"}],\"namespace\":\"workspace:demo\"},\"stop_conditions\":[],\"version\":1}",
      "sha256_by_domain": [
        {
          "domain": "goal.definition.v1",
          "hash": "4a1a63379196ecbf46ace4bb16549b2a7ff5cbd052131ffacd0b3b27177128c9"
        }
      ],
      "sha256": "4a1a63379196ecbf46ace4bb16549b2a7ff5cbd052131ffacd0b3b27177128c9"
    }
  ],
  "reject_cases": [
    {
      "name": "float_1_5",
      "raw_json": "1.5",
      "reason": "numbers must be safe integers only"
    },
    {
      "name": "negative_zero",
      "raw_json": "-0",
      "reason": "negative zero forbidden"
    },
    {
      "name": "integer_beyond_safe",
      "raw_json": "9007199254740992",
      "reason": "outside safe integer range"
    },
    {
      "name": "duplicate_keys",
      "raw_json": "{\"a\":1,\"a\":2}",
      "reason": "duplicate keys rejected before canonicalization"
    },
    {
      "name": "lone_surrogate",
      "raw_json": "\"\\ud800\"",
      "reason": "invalid Unicode scalar"
    },
    {
      "name": "nonfinite_nan",
      "raw_json": "NaN",
      "reason": "not valid strict JSON"
    },
    {
      "name": "unknown_field",
      "raw_json": "{\"record_type\":\"goal.evaluation_report.v1\",\"evaluator_ref\":{}}",
      "reason": "schema/runtime rejects self-reported fields"
    }
  ]
}
