# Prelude

Use built-in types, traits and the five functions available in every file.

These names are always in scope. · [Read the guide](../stdlib/prelude.md)

<!-- finch-api:prelude -->

```finch
func main() {
    let names = ["Ada", "Grace"]
    let first: String? = names.first
    guard let first else { return }
    precondition(first.count == 3)
    print(first)
}
```
