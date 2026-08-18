Create Dynamic DNS entries in Route53

```bash
Update Route53 A/AAAA records for a dynamic-IP host

Usage: route53-ddns [OPTIONS] --record <RECORD>

Options:
      --zone-id <ZONE_ID>        Route53 hosted zone ID. Looked up by domain if omitted
      --record <RECORD>          Record name to update
      --ttl <TTL>                TTL to set on upsert [default: 300]
      --dry-run                  Print planned changes without calling AWS
      --cache-file <CACHE_FILE>  Path to the local IP cache file
  -h, --help                     Print help
```
