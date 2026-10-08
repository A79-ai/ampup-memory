#!/bin/sh
# Create the `memstore` catalog on the local S3 store and give the root principal full access to it.
set -e
P=http://polaris:8181
TOKEN=$(curl -sf -X POST $P/api/catalog/v1/oauth/tokens \
  -d grant_type=client_credentials -d client_id=root -d client_secret=s3cr3t \
  -d scope=PRINCIPAL_ROLE:ALL | sed -E 's/.*"access_token":"([^"]+)".*/\1/')
H="Authorization: Bearer $TOKEN"
curl -s -X POST $P/api/management/v1/catalogs -H "$H" -H 'Content-Type: application/json' -d '{
  "catalog": {
    "name": "memstore", "type": "INTERNAL",
    "properties": {"default-base-location": "s3://warehouse/memstore"},
    "storageConfigInfo": {
      "storageType": "S3", "allowedLocations": ["s3://warehouse/"],
      "endpoint": "http://localhost:9000", "endpointInternal": "http://s3:9000",
      "pathStyleAccess": true, "stsUnavailable": true
    }
  }
}'
curl -sf -X PUT $P/api/management/v1/catalogs/memstore/catalog-roles/catalog_admin/grants \
  -H "$H" -H 'Content-Type: application/json' \
  -d '{"grant": {"type": "catalog", "privilege": "CATALOG_MANAGE_CONTENT"}}'
curl -sf -X PUT $P/api/management/v1/principal-roles/service_admin/catalog-roles/memstore \
  -H "$H" -H 'Content-Type: application/json' \
  -d '{"catalogRole": {"name": "catalog_admin"}}'
echo "polaris catalog memstore ready"
