//! Scenes Management on the switches: rs-matter's handler, which reads
//! FabricSceneInfo whole but refuses a read of one of its rows. The
//! Interaction Model reads a list row by row when a report's chunk ends inside
//! it, and the refusal then abandons the whole read, a controller's wildcard
//! read of the node included. This reads the row from the whole list.

use rs_matter::dm::clusters::decl::scenes_management::{
    AddSceneRequest, AddSceneResponseBuilder, ClusterAsyncHandler, CopySceneRequest, CopySceneResponseBuilder,
    GetSceneMembershipRequest, GetSceneMembershipResponseBuilder, RecallSceneRequest, RemoveAllScenesRequest,
    RemoveAllScenesResponseBuilder, RemoveSceneRequest, RemoveSceneResponseBuilder, SceneInfoStruct,
    SceneInfoStructArrayBuilder, SceneInfoStructBuilder, StoreSceneRequest, StoreSceneResponseBuilder,
    ViewSceneRequest, ViewSceneResponseBuilder,
};
use rs_matter::dm::{ArrayAttributeRead, Cluster, HandlerContext, InvokeContext, LifecycleOp, ReadContext};
use rs_matter::error::{Error, ErrorCode};
use rs_matter::tlv::{TLVArray, TLVBuilderParent, TLVElement, TLVTag, TLVWriteParent};
use rs_matter::utils::storage::WriteBuf;

pub struct Scenes<H>(pub H);

impl<H: ClusterAsyncHandler> ClusterAsyncHandler for Scenes<H> {
    const CLUSTER: Cluster<'static> = H::CLUSTER;

    fn dataver(&self) -> u32 {
        self.0.dataver()
    }

    fn dataver_changed(&self) {
        self.0.dataver_changed()
    }

    fn lifecycle(&self, ctx: impl HandlerContext, op: LifecycleOp) -> Result<(), Error> {
        self.0.lifecycle(ctx, op)
    }

    async fn run(&self, ctx: impl HandlerContext) -> Result<(), Error> {
        self.0.run(ctx).await
    }

    async fn scene_table_size(&self, ctx: impl ReadContext) -> Result<u16, Error> {
        self.0.scene_table_size(ctx).await
    }

    async fn fabric_scene_info<P: TLVBuilderParent>(
        &self,
        ctx: impl ReadContext,
        builder: ArrayAttributeRead<SceneInfoStructArrayBuilder<P>, SceneInfoStructBuilder<P>>,
    ) -> Result<P, Error> {
        let ArrayAttributeRead::ReadOne(index, entry) = builder else {
            return self.0.fabric_scene_info(ctx, builder).await;
        };
        // The whole list is one row per fabric the reader sees.
        let mut buf = [0u8; 256];
        let mut wb = WriteBuf::new(&mut buf);
        let all = SceneInfoStructArrayBuilder::new(TLVWriteParent::new("scenes", &mut wb), &TLVTag::Anonymous)?;
        self.0.fabric_scene_info(&ctx, ArrayAttributeRead::ReadAll(all)).await?;
        let len = wb.get_tail();
        let rows: TLVArray<'_, SceneInfoStruct<'_>> = TLVArray::new(TLVElement::new(&buf[..len]))?;
        let row = rows.iter().nth(index as usize).ok_or(ErrorCode::ConstraintError)??;
        entry
            .scene_count(row.scene_count()?)?
            .current_scene(row.current_scene()?)?
            .current_group(row.current_group()?)?
            .scene_valid(row.scene_valid()?)?
            .remaining_capacity(row.remaining_capacity()?)?
            .fabric_index(row.fabric_index()?)?
            .end()
    }

    async fn handle_add_scene<P: TLVBuilderParent>(
        &self,
        ctx: impl InvokeContext,
        request: AddSceneRequest<'_>,
        response: AddSceneResponseBuilder<P>,
    ) -> Result<P, Error> {
        self.0.handle_add_scene(ctx, request, response).await
    }

    async fn handle_view_scene<P: TLVBuilderParent>(
        &self,
        ctx: impl InvokeContext,
        request: ViewSceneRequest<'_>,
        response: ViewSceneResponseBuilder<P>,
    ) -> Result<P, Error> {
        self.0.handle_view_scene(ctx, request, response).await
    }

    async fn handle_remove_scene<P: TLVBuilderParent>(
        &self,
        ctx: impl InvokeContext,
        request: RemoveSceneRequest<'_>,
        response: RemoveSceneResponseBuilder<P>,
    ) -> Result<P, Error> {
        self.0.handle_remove_scene(ctx, request, response).await
    }

    async fn handle_remove_all_scenes<P: TLVBuilderParent>(
        &self,
        ctx: impl InvokeContext,
        request: RemoveAllScenesRequest<'_>,
        response: RemoveAllScenesResponseBuilder<P>,
    ) -> Result<P, Error> {
        self.0.handle_remove_all_scenes(ctx, request, response).await
    }

    async fn handle_store_scene<P: TLVBuilderParent>(
        &self,
        ctx: impl InvokeContext,
        request: StoreSceneRequest<'_>,
        response: StoreSceneResponseBuilder<P>,
    ) -> Result<P, Error> {
        self.0.handle_store_scene(ctx, request, response).await
    }

    async fn handle_recall_scene(&self, ctx: impl InvokeContext, request: RecallSceneRequest<'_>) -> Result<(), Error> {
        self.0.handle_recall_scene(ctx, request).await
    }

    async fn handle_get_scene_membership<P: TLVBuilderParent>(
        &self,
        ctx: impl InvokeContext,
        request: GetSceneMembershipRequest<'_>,
        response: GetSceneMembershipResponseBuilder<P>,
    ) -> Result<P, Error> {
        self.0.handle_get_scene_membership(ctx, request, response).await
    }

    async fn handle_copy_scene<P: TLVBuilderParent>(
        &self,
        ctx: impl InvokeContext,
        request: CopySceneRequest<'_>,
        response: CopySceneResponseBuilder<P>,
    ) -> Result<P, Error> {
        self.0.handle_copy_scene(ctx, request, response).await
    }
}
