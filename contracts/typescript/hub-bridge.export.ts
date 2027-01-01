// Exported from docs/openapi.json by contracts/typescript/export.mjs. Do not edit: run
// `node contracts/typescript/export.mjs` after the document changes.

/** The exported document, as on disk when this file was written. */
export const source = {
  "document": "docs/openapi.json",
  "openapi": "3.1.0",
  "version": "0.1.0"
} as const;

/** Operations a panel may and may not call through the `api.send` bridge. */
export const scope = {
  "origin": "https://hub.orbit",
  "eligible": {
    "operation-show": {
      "method": "GET",
      "path": "/api/v1/operations/{id}"
    }
  },
  "denied": {
    "conn-environment-session": {
      "method": "GET",
      "path": "/api/v1/conn/environments/{environment}/session",
      "reason": "HTTP-only: the held session answer carries a bearer token that must not reach a panel, agent, log or tool.",
      "detected": "marked x-orbit-http-only"
    }
  }
} as const;

/** The eligible operations' path items and the components they reference, as published. */
export const document = {
  "paths": {
    "/api/v1/operations/{id}": {
      "get": {
        "operationId": "operation-show",
        "summary": "Show an Operation",
        "tags": [
          "Operations"
        ],
        "description": "Returns one Operation by UUID with its redacted compact public `input`, status, `progress` phases, result, error, and `poll_after_seconds` backoff. Resumed Operations keep the same UUID and stay `running` until done; interrupted Operations end `failed` with `error` starting with `interrupted:`. The consumer that started a Conn session hold can read that Operation while it has access to the serving node.",
        "parameters": [
          {
            "name": "id",
            "in": "path",
            "required": true,
            "description": "Operation UUID.",
            "schema": {
              "type": "string",
              "format": "uuid"
            },
            "example": "9d6b1e5c-4a3f-4a1b-9f0e-6d2c3f5a7b81"
          }
        ],
        "responses": {
          "200": {
            "description": "The Operation record.",
            "content": {
              "application/json": {
                "schema": {
                  "$ref": "#/components/schemas/OperationEnvelope"
                },
                "examples": {
                  "conn_session_hold_succeeded": {
                    "summary": "A finished conn.session_hold",
                    "value": {
                      "data": {
                        "id": "00000000-0000-4000-8000-000000000001",
                        "node": "dev",
                        "kind": "conn.session_hold",
                        "input": {
                          "held_id": 1,
                          "instance_id": 1,
                          "consumer": "phone"
                        },
                        "status": "succeeded",
                        "result": {
                          "instance_id": 1,
                          "consumer": "phone",
                          "session_id": "00000000-0000-4000-8000-000000000002"
                        },
                        "error": null,
                        "error_code": null,
                        "created_at": "2026-01-01T00:00:00+00:00",
                        "finished_at": "2026-01-01T00:00:01+00:00",
                        "poll_after_seconds": null,
                        "progress": []
                      }
                    }
                  },
                  "conn_session_hold_failed": {
                    "summary": "A failed conn.session_hold with its error_code",
                    "value": {
                      "data": {
                        "id": "00000000-0000-4000-8000-000000000003",
                        "node": "dev",
                        "kind": "conn.session_hold",
                        "input": {
                          "held_id": 2,
                          "instance_id": 1,
                          "consumer": "tablet"
                        },
                        "status": "failed",
                        "result": null,
                        "error": "conn.environment_asleep: instance 1 is asleep",
                        "error_code": "conn.environment_asleep",
                        "created_at": "2026-01-01T00:00:00+00:00",
                        "finished_at": "2026-01-01T00:00:01+00:00",
                        "poll_after_seconds": null,
                        "progress": []
                      }
                    }
                  }
                }
              }
            }
          },
          "403": {
            "$ref": "#/components/responses/Forbidden"
          },
          "404": {
            "$ref": "#/components/responses/NotFound"
          }
        },
        "x-orbit-http-only": false
      }
    }
  },
  "components": {
    "responses": {
      "Forbidden": {
        "description": "Unknown WireGuard peer (`peer.identity_unknown`), forbidden cross-origin browser request (`peer.origin_forbidden`), or missing node access grant (`node_access.required`, with `details.consumer_node` and `details.serving_node`).",
        "content": {
          "application/json": {
            "schema": {
              "$ref": "#/components/schemas/ErrorResponse"
            }
          }
        }
      },
      "NotFound": {
        "description": "The requested resource was not found (`not_found`).",
        "content": {
          "application/json": {
            "schema": {
              "$ref": "#/components/schemas/ErrorResponse"
            }
          }
        }
      }
    },
    "schemas": {
      "ErrorResponse": {
        "type": "object",
        "required": [
          "error"
        ],
        "properties": {
          "error": {
            "type": "object",
            "required": [
              "code",
              "message"
            ],
            "properties": {
              "code": {
                "type": "string",
                "description": "Machine-readable error code."
              },
              "message": {
                "type": "string",
                "description": "Human-readable error description."
              },
              "details": {
                "type": "object",
                "additionalProperties": true,
                "description": "Optional structured fields describing a refusal: for `validation.failed`, maps each invalid field name to an array of error messages; for extension conflicts, names `extension` and `dependency` or `required_by`."
              }
            },
            "description": "The refusal. Branch on its `code`."
          }
        },
        "description": "The Hub's error body, `{\"error\": {...}}`."
      },
      "Operation": {
        "type": "object",
        "required": [
          "id",
          "node",
          "kind",
          "input",
          "status",
          "result",
          "error",
          "error_code",
          "created_at",
          "finished_at",
          "poll_after_seconds"
        ],
        "properties": {
          "id": {
            "type": "string",
            "format": "uuid",
            "description": "Operation UUID."
          },
          "node": {
            "type": "string",
            "description": "Target node name, or `*` for a `node.converge` over several nodes."
          },
          "kind": {
            "type": "string",
            "description": "Operation kind, such as `node.add`, `node.remove`, `node.agent_remove`, `node.converge`, `node.action`, `node.role_add`, `node.role_remove`, `instance.create`, `instance.destroy`, `instance.deploy`, `instance.clone`, `instance.rollback`, `instance.sync_environment`, `process.create`, `process.start`, `process.stop`, `process.restart`, `process.destroy`, `process.install_instance_definitions`, `route.create`, `route.target_set`, `route.destroy`, `route.caddy_converge`, `database_server.create`, `database.create`, `database.destroy`, `database_user.create`, `websocket.app_create`, `websocket.app_destroy`, `tool.install`, `tool.update`, `tool.remove`, `tool.converge`, `tool.apt_repository_add`, `tool.apt_repository_remove`, `conn.session_hold`, or `conn.pairing_revoke`."
          },
          "input": {
            "description": "Public input parameters for the Operation with internal fields removed and secret patterns in string values redacted to `[REDACTED]`. `operation:show` returns a compact view keeping only scalars (`null`, booleans, numbers) and strings up to 512 bytes; `202 Accepted` responses return the full public input. An object for most kinds; a `node.action` may carry any JSON value."
          },
          "status": {
            "$ref": "#/components/schemas/OperationStatus"
          },
          "result": {
            "description": "Result payload once finished, or null. Its shape depends on the kind: an object for most kinds, while a `node.action` (such as `instance.destroy`'s teardown report, an array) may answer any JSON value."
          },
          "error": {
            "type": [
              "string",
              "null"
            ],
            "description": "Error message if the Operation failed, or null."
          },
          "error_code": {
            "type": [
              "string",
              "null"
            ],
            "description": "Stable code of the failure, such as `conn.environment_asleep`, if the Operation failed, or null. Branch on this code, not on `error`."
          },
          "created_at": {
            "type": "string",
            "format": "date-time",
            "description": "UTC timestamp when the Operation was created."
          },
          "finished_at": {
            "type": [
              "string",
              "null"
            ],
            "format": "date-time",
            "description": "UTC timestamp when the Operation finished, or null while running."
          },
          "poll_after_seconds": {
            "type": [
              "integer",
              "null"
            ],
            "description": "Seconds to wait before polling again while running (starts at 2 seconds, grows by 1 every 10 seconds after the first 10 seconds, capped at 15 seconds), or null once finished."
          },
          "progress": {
            "type": "array",
            "description": "Shown by `operation:show`: the phases of a whole action as the node reported them, in the order they started.",
            "items": {
              "type": "object",
              "required": [
                "phase",
                "state",
                "seconds"
              ],
              "properties": {
                "phase": {
                  "type": "string",
                  "description": "The phase name."
                },
                "state": {
                  "type": "string",
                  "description": "The phase's state as the node reported it, such as `running`, `done`, `skipped`, `failed`, `interrupted` or `cancelled`. A node may report others; treat an unknown state as unknown, not as an end."
                },
                "seconds": {
                  "type": [
                    "number",
                    "null"
                  ],
                  "description": "Seconds the phase took, or null while it runs."
                }
              },
              "description": "One phase of a whole action, as the node reported it."
            }
          },
          "target": {
            "$ref": "#/components/schemas/TaskTarget",
            "description": "Shown by `operation:show` when the Operation is about a task, and absent for every other."
          }
        },
        "description": "An Operation as the Hub shows it, with its redacted public input."
      },
      "OperationEnvelope": {
        "type": "object",
        "required": [
          "data"
        ],
        "properties": {
          "data": {
            "$ref": "#/components/schemas/Operation"
          }
        }
      },
      "OperationStatus": {
        "type": "string",
        "enum": [
          "queued",
          "running",
          "succeeded",
          "failed",
          "cancelled"
        ],
        "description": "Operation lifecycle status."
      },
      "TaskTarget": {
        "type": "object",
        "required": [
          "type",
          "id",
          "name"
        ],
        "properties": {
          "type": {
            "type": "string",
            "enum": [
              "task"
            ],
            "description": "The kind of target."
          },
          "id": {
            "type": "integer",
            "description": "The number that `task:show` takes."
          },
          "name": {
            "type": [
              "string",
              "null"
            ],
            "description": "The task's identifier, its Project's code and its own number, such as `ABC-12`. Null when the task was deleted or has no number of its own, when the caller may not read it, or while the `tasks` extension is off."
          },
          "title": {
            "type": "string",
            "description": "The task's title. Absent when `name` is null."
          }
        },
        "description": "A task that an Operation or an Activity record is about."
      }
    }
  }
} as const;
