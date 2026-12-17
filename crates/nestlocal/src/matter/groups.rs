//! The Groups cluster, on the switches and the fan: rs-matter's handler,
//! whose membership changes also change Group Key Management's GroupTable
//! on the root endpoint. rs-matter leaves that change unreported; this
//! reports it, so a subscriber's GroupTable stays current.

use rs_matter::dm::clusters::decl::group_key_management;
use rs_matter::dm::clusters::groups::{
    self, AddGroupIfIdentifyingRequest, AddGroupRequest, AddGroupResponseBuilder, GetGroupMembershipRequest,
    GetGroupMembershipResponseBuilder, GroupsHandler, NameSupportBitmap, RemoveGroupRequest,
    RemoveGroupResponseBuilder, ViewGroupRequest, ViewGroupResponseBuilder,
};
use rs_matter::dm::{endpoints, AttrId, Cluster, HandlerContext, InvokeContext, LifecycleOp, ReadContext};
use rs_matter::error::Error;
use rs_matter::tlv::TLVBuilderParent;

pub struct Groups<'a>(pub GroupsHandler<'a>);

/// GroupTable has changed, for the node's subscribers.
fn table_changed(ctx: &impl InvokeContext) {
    ctx.notify_attr_changed(
        endpoints::ROOT_ENDPOINT_ID,
        group_key_management::FULL_CLUSTER.id,
        group_key_management::AttributeId::GroupTable as AttrId,
    );
}

impl groups::ClusterHandler for Groups<'_> {
    const CLUSTER: Cluster<'static> = <GroupsHandler as groups::ClusterHandler>::CLUSTER;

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

    fn name_support(&self, ctx: impl ReadContext) -> Result<NameSupportBitmap, Error> {
        self.0.name_support(ctx)
    }

    fn handle_add_group<P: TLVBuilderParent>(
        &self,
        ctx: impl InvokeContext,
        request: AddGroupRequest<'_>,
        response: AddGroupResponseBuilder<P>,
    ) -> Result<P, Error> {
        let parent = self.0.handle_add_group(&ctx, request, response)?;
        table_changed(&ctx);
        Ok(parent)
    }

    fn handle_view_group<P: TLVBuilderParent>(
        &self,
        ctx: impl InvokeContext,
        request: ViewGroupRequest<'_>,
        response: ViewGroupResponseBuilder<P>,
    ) -> Result<P, Error> {
        self.0.handle_view_group(ctx, request, response)
    }

    fn handle_get_group_membership<P: TLVBuilderParent>(
        &self,
        ctx: impl InvokeContext,
        request: GetGroupMembershipRequest<'_>,
        response: GetGroupMembershipResponseBuilder<P>,
    ) -> Result<P, Error> {
        self.0.handle_get_group_membership(ctx, request, response)
    }

    fn handle_remove_group<P: TLVBuilderParent>(
        &self,
        ctx: impl InvokeContext,
        request: RemoveGroupRequest<'_>,
        response: RemoveGroupResponseBuilder<P>,
    ) -> Result<P, Error> {
        let parent = self.0.handle_remove_group(&ctx, request, response)?;
        table_changed(&ctx);
        Ok(parent)
    }

    fn handle_remove_all_groups(&self, ctx: impl InvokeContext) -> Result<(), Error> {
        self.0.handle_remove_all_groups(&ctx)?;
        table_changed(&ctx);
        Ok(())
    }

    fn handle_add_group_if_identifying(
        &self,
        ctx: impl InvokeContext,
        request: AddGroupIfIdentifyingRequest<'_>,
    ) -> Result<(), Error> {
        self.0.handle_add_group_if_identifying(&ctx, request)?;
        table_changed(&ctx);
        Ok(())
    }
}
