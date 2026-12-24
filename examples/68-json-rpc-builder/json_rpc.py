from __future__ import annotations

import dataclasses
import json
from typing import NewType

from typhon_runtime import Err, Ok, Result, try_result
from typhon_runtime import Err as __typhon_Err__
from typhon_runtime.cast import checked_cast as __typhon_checked_cast__

RequestId = NewType("RequestId", int)


@dataclasses.dataclass(slots=True)
class JsonRpcError:
    code: int
    message: str


type Response = Success | Failure


@dataclasses.dataclass(slots=True)
class Success:
    id: RequestId
    result: dict[str, str]


@dataclasses.dataclass(slots=True)
class Failure:
    id: RequestId
    error: JsonRpcError


@dataclasses.dataclass(slots=True)
class Client:
    next_id: int = 1

    def make_request(
        self, method: str, params: dict[str, str]
    ) -> tuple[RequestId, str]:
        req_id: RequestId = RequestId(self.next_id)
        self.next_id = self.next_id + 1
        payload: dict[str, object] = {
            "jsonrpc": "2.0",
            "id": req_id,
            "method": method,
            "params": params,
        }
        return (req_id, json.dumps(payload, sort_keys=True))


def parse_response(text: str, expect_id: RequestId) -> Result[Response, JsonRpcError]:
    __typhon_q_0__ = try_result(
        lambda: json.loads(text),
        lambda e: JsonRpcError(code=-32700, message=f"parse error: {e}"),
    )
    if isinstance(__typhon_q_0__, __typhon_Err__):
        return __typhon_q_0__
    payload: object = __typhon_q_0__.value
    if not isinstance(payload, dict):
        return Err(JsonRpcError(code=-32600, message="expected a response object"))
    raw: dict[str, object] = __typhon_checked_cast__(payload, dict[str, object])
    if raw.get("jsonrpc") != "2.0":
        return Err(JsonRpcError(code=-32600, message="not a jsonrpc 2.0 response"))
    if type(raw.get("id")) is not int or raw.get("id") != expect_id:
        return Err(JsonRpcError(code=-32600, message="unexpected response id"))
    if ("error" in raw) == ("result" in raw):
        return Err(
            JsonRpcError(code=-32600, message="expected exactly one result or error")
        )
    try:
        if "error" in raw:
            err_dict: dict[str, object] = __typhon_checked_cast__(
                raw["error"], dict[str, object]
            )
            code: int = __typhon_checked_cast__(err_dict["code"], int)
            message: str = __typhon_checked_cast__(err_dict["message"], str)
            err: JsonRpcError = JsonRpcError(code=code, message=message)
            return Ok(Failure(id=expect_id, error=err))
        typed_res: dict[str, str] = {}
        res_raw: dict[str, object] = __typhon_checked_cast__(
            raw["result"], dict[str, object]
        )
        for k, v in res_raw.items():
            typed_res[str(k)] = str(v)
        return Ok(Success(id=expect_id, result=typed_res))
    except (KeyError, TypeError) as e:
        return Err(JsonRpcError(code=-32600, message=f"malformed response: {e}"))


def main() -> None:
    client: Client = Client()
    (req_id, request) = client.make_request("get_user", {"id": "42"})
    print(f"request {req_id}: {request}")
    server_reply: str = (
        '{"jsonrpc":"2.0","id":1,"result":{"name":"Ada","email":"ada@example.com"}}'
    )
    match parse_response(server_reply, req_id):
        case Ok(Success(id, result)):
            print(f"success id={id}: {result}")
        case Ok(Failure(id, error)):
            print(f"failure id={id}: code={error.code} msg={error.message}")
        case Err(e):
            print(f"transport error: code={e.code} msg={e.message}")


if __name__ == "__main__":
    main()
