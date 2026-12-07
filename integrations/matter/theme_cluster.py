"""CHIP attribute descriptors for the unfr0zen theme deployment cluster."""

from chip import ChipUtility
from chip.clusters.ClusterObjects import (
    ClusterAttributeDescriptor,
    ClusterObjectFieldDescriptor,
)
from chip.tlv import uint

CLUSTER_ID = 0xFFF1FC01


class Protocol(ClusterAttributeDescriptor):
    @ChipUtility.classproperty
    def cluster_id(cls):
        return CLUSTER_ID

    @ChipUtility.classproperty
    def attribute_id(cls):
        return 0

    @ChipUtility.classproperty
    def attribute_type(cls):
        return ClusterObjectFieldDescriptor(Type=uint)


class Request(ClusterAttributeDescriptor):
    @ChipUtility.classproperty
    def cluster_id(cls):
        return CLUSTER_ID

    @ChipUtility.classproperty
    def attribute_id(cls):
        return 1

    @ChipUtility.classproperty
    def attribute_type(cls):
        return ClusterObjectFieldDescriptor(Type=bytes)


class Response(ClusterAttributeDescriptor):
    @ChipUtility.classproperty
    def cluster_id(cls):
        return CLUSTER_ID

    @ChipUtility.classproperty
    def attribute_id(cls):
        return 2

    @ChipUtility.classproperty
    def attribute_type(cls):
        return ClusterObjectFieldDescriptor(Type=bytes)
