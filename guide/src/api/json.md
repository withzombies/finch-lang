# json

Encode and decode typed values as JSON.

`import json` · [Read the guide](../stdlib/codecs.md)

<!-- finch-api:json -->

```finch
import json

struct Stop: Encode, Decode {
    let name: String
    let platform: Int
}

func main() -> Result<Void, JsonError> {
    let next = Stop(name: "Union", platform: 4)
    let text = json.encode(next)?
    let decoded: Stop = json.decode(text)?
    precondition(decoded.platform == 4)
    return .ok(())
}
```
