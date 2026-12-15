use crate::{
    AppState,
    connection::{self, ApiError},
    listing::{PageQuery, bad, page_total},
    rpc,
};
use axum::{
    Json,
    extract::{Query, State},
};
use serde_json::{Value, json};

pub(crate) async fn list(
    State(state): State<AppState>,
    Query(query): Query<PageQuery>,
) -> Result<Json<Value>, ApiError> {
    let offset = query.offset()?;
    if !query.state.is_empty() {
        return Err(bad("Volume pages do not support state filters"));
    }
    let requested = rpc::Paging {
        limit: query.page_size as i32,
        number: query.page as i64,
        total: None,
    };
    let response = state
        .client()
        .await?
        .list_volumes(rpc::ListVolumesRequest {
            paging: Some(requested),
        })
        .await;
    let (items, total) = match response {
        Ok(response) => {
            let response = response.into_inner();
            let paging = response.paging.as_ref().ok_or_else(|| {
                connection::upstream("Flame volume listing requires native paging")
            })?;
            let total = page_total(paging, &requested, response.volumes.len())?;
            let items = response
                .volumes
                .into_iter()
                .map(project)
                .collect::<Result<Vec<_>, _>>()?;
            (items, total)
        }
        // The method is absent on Flame releases that predate volumes.
        Err(error) if error.code() == tonic::Code::Unimplemented => (vec![], 0),
        Err(error) => return Err(connection::upstream(error)),
    };
    Ok(Json(json!({
        "items":items,"page":query.page,"pageSize":query.page_size,"total":total,
        "hasNext":(offset as u64).saturating_add(query.page_size as u64)<total,
        "observedAt":chrono::Utc::now().to_rfc3339()
    })))
}

fn project(volume: rpc::Volume) -> Result<Value, ApiError> {
    let attributes = volume
        .attributes
        .filter(|attributes| !attributes.name.is_empty())
        .ok_or_else(|| connection::upstream("Missing Flame volume attributes"))?;
    let state = match rpc::VolumeState::try_from(volume.state) {
        Ok(rpc::VolumeState::Provisioning) => "Provisioning",
        Ok(rpc::VolumeState::Ready) => "Ready",
        Ok(rpc::VolumeState::Deleting) => "Deleting",
        Ok(rpc::VolumeState::Failed) => "Failed",
        Err(_) => "Unknown",
    };
    Ok(json!({
        "id":volume.id,"name":attributes.name,"state":state,"driver":attributes.driver,
        "driverName":volume.driver_name,"capacity":volume.capacity_bytes,
        "requestedCapacity":attributes.capacity_bytes,"readOnly":attributes.read_only
    }))
}
