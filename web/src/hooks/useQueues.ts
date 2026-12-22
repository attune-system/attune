import { useId, useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { QueuesService } from "@/api";
import {
  WorkQueuesService,
  WorkQueueItemStatus,
  type ApplyWorkQueueItemsRequest,
  type CreateWorkQueueRequest,
  type EnqueueWorkQueueItemRequest,
  type ListQueueItemsParams,
  type ListQueuesParams,
  type PreviewWorkQueueItemsRequest,
  type UpdateWorkQueueItemRequest,
  type UpdateWorkQueueRequest,
} from "@/api/queues";
import { OpenAPI } from "@/api/core/OpenAPI";
import { request as apiRequest } from "@/api/core/request";
import type { PaginatedApiResponse, WorkQueueSummary } from "@/api/queues";

const queueKeys = {
  all: ["queues"] as const,
  lists: () => [...queueKeys.all, "list"] as const,
  list: (params?: ListQueuesParams) => [...queueKeys.lists(), params] as const,
  details: () => [...queueKeys.all, "detail"] as const,
  detail: (ref: string) => [...queueKeys.details(), ref] as const,
  items: (ref: string) => [...queueKeys.detail(ref), "items"] as const,
  itemList: (ref: string, params?: ListQueueItemsParams) =>
    [...queueKeys.items(ref), params] as const,
  item: (ref: string, itemId: number) =>
    [...queueKeys.items(ref), itemId] as const,
};

export function useQueues(params?: ListQueuesParams) {
  return useQuery({
    queryKey: queueKeys.list(params),
    queryFn: () => WorkQueuesService.listQueues(params),
    staleTime: 30000,
  });
}

export function usePackQueues(packRef: string) {
  return useQuery({
    queryKey: [...queueKeys.lists(), "pack", packRef],
    queryFn: () =>
      apiRequest<PaginatedApiResponse<WorkQueueSummary>>(OpenAPI, {
        method: "GET",
        url: "/api/v1/packs/{pack_ref}/queues",
        path: { pack_ref: packRef },
        query: { page: 1, page_size: 50 },
      }),
    enabled: !!packRef,
    staleTime: 30000,
  });
}

export function useQueue(ref: string) {
  return useQuery({
    queryKey: queueKeys.detail(ref),
    queryFn: () => WorkQueuesService.getQueue({ ref }),
    enabled: !!ref,
    staleTime: 30000,
    refetchInterval: (query) =>
      query.state.data?.data.manual_dispatch_pending ? 2000 : false,
  });
}

export function useCreateQueue() {
  const queryClient = useQueryClient();

  return useMutation({
    mutationFn: (data: CreateWorkQueueRequest) =>
      WorkQueuesService.createQueue({ requestBody: data }),
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: queueKeys.all });
    },
  });
}

export function useUpdateQueue() {
  const queryClient = useQueryClient();

  return useMutation({
    mutationFn: ({
      ref,
      data,
    }: {
      ref: string;
      data: UpdateWorkQueueRequest;
    }) => WorkQueuesService.updateQueue({ ref, requestBody: data }),
    onSuccess: (_response, variables) => {
      queryClient.invalidateQueries({ queryKey: queueKeys.all });
      queryClient.invalidateQueries({
        queryKey: queueKeys.detail(variables.ref),
      });
    },
  });
}

export function useDeleteQueue() {
  const queryClient = useQueryClient();

  return useMutation({
    mutationFn: (ref: string) => WorkQueuesService.deleteQueue({ ref }),
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: queueKeys.all });
    },
  });
}

export function useStepQueue() {
  const queryClient = useQueryClient();

  return useMutation({
    mutationFn: (request: string | { ref: string; bulk: true }) =>
      typeof request === "string"
        ? QueuesService.stepQueue({ ref: request })
        : QueuesService.runBulkQueue({ ref: request.ref }),
    onSettled: (_response, _error, request) =>
      queryClient.invalidateQueries({
        queryKey: queueKeys.detail(
          typeof request === "string" ? request : request.ref,
        ),
      }),
  });
}

export function useQueueItems(ref: string, params?: ListQueueItemsParams) {
  return useQuery({
    queryKey: queueKeys.itemList(ref, params),
    queryFn: () => WorkQueuesService.listQueueItems({ ref, ...params }),
    enabled: !!ref,
    staleTime: 15000,
  });
}

export function useQueueLeasedItems(
  ref: string,
  { enabled, poll }: { enabled: boolean; poll: boolean },
) {
  const observerId = useId();
  const [leaseRead, setLeaseRead] = useState({ ref, enabled, revision: 0 });
  if (leaseRead.ref !== ref || leaseRead.enabled !== enabled) {
    setLeaseRead({ ref, enabled, revision: leaseRead.revision + 1 });
  }

  return useQuery({
    // Start a fresh lease read when the control becomes available, including
    // when a dispatch clears while an older read is still in flight.
    queryKey: [
      ...queueKeys.items(ref),
      "leased",
      observerId,
      leaseRead.revision,
    ],
    queryFn: () =>
      WorkQueuesService.listQueueItems({
        ref,
        statuses: [WorkQueueItemStatus.LEASED],
        pageSize: 1,
      }),
    enabled: !!ref && enabled,
    staleTime: 15000,
    refetchInterval: (query) =>
      poll || query.state.data?.items.length ? 2000 : false,
  });
}

export function useQueueItem(ref: string, itemId: number | null) {
  return useQuery({
    queryKey: queueKeys.item(ref, itemId ?? 0),
    queryFn: () => QueuesService.getQueueItem({ ref, itemId: itemId! }),
    enabled: !!ref && itemId != null && itemId > 0,
    staleTime: 3000,
    refetchInterval: (query) => {
      const status = query.state.data?.data.status;
      return status &&
        ["completed", "failed", "skipped", "cancelled"].includes(status)
        ? false
        : 3000;
    },
  });
}

export function usePreviewQueueItemsBySelector() {
  return useMutation({
    mutationFn: ({
      ref,
      data,
    }: {
      ref: string;
      data: PreviewWorkQueueItemsRequest;
    }) =>
      WorkQueuesService.previewQueueItemsBySelector({ ref, requestBody: data }),
  });
}

export function useApplyQueueItemsBySelector() {
  const queryClient = useQueryClient();

  return useMutation({
    mutationFn: ({
      ref,
      data,
    }: {
      ref: string;
      data: ApplyWorkQueueItemsRequest;
    }) =>
      WorkQueuesService.applyQueueItemsBySelector({ ref, requestBody: data }),
    onSuccess: (_response, variables) => {
      queryClient.invalidateQueries({
        queryKey: queueKeys.items(variables.ref),
      });
      queryClient.invalidateQueries({
        queryKey: queueKeys.detail(variables.ref),
      });
    },
  });
}

export function useEnqueueQueueItem() {
  const queryClient = useQueryClient();

  return useMutation({
    mutationFn: ({
      ref,
      data,
    }: {
      ref: string;
      data: EnqueueWorkQueueItemRequest;
    }) => WorkQueuesService.enqueueQueueItem({ ref, requestBody: data }),
    onSuccess: (_response, variables) => {
      queryClient.invalidateQueries({
        queryKey: queueKeys.items(variables.ref),
      });
      queryClient.invalidateQueries({
        queryKey: queueKeys.detail(variables.ref),
      });
    },
  });
}

export function useUpdateQueueItem() {
  const queryClient = useQueryClient();

  return useMutation({
    mutationFn: ({
      ref,
      itemId,
      data,
    }: {
      ref: string;
      itemId: number;
      data: UpdateWorkQueueItemRequest;
    }) => WorkQueuesService.updateQueueItem({ ref, itemId, requestBody: data }),
    onSuccess: (_response, variables) => {
      queryClient.invalidateQueries({
        queryKey: queueKeys.items(variables.ref),
      });
      queryClient.invalidateQueries({
        queryKey: queueKeys.detail(variables.ref),
      });
    },
  });
}

export function useDeleteQueueItem() {
  const queryClient = useQueryClient();

  return useMutation({
    mutationFn: ({ ref, itemId }: { ref: string; itemId: number }) =>
      WorkQueuesService.deleteQueueItem({ ref, itemId }),
    onSuccess: (_response, variables) => {
      queryClient.invalidateQueries({
        queryKey: queueKeys.items(variables.ref),
      });
      queryClient.invalidateQueries({
        queryKey: queueKeys.detail(variables.ref),
      });
    },
  });
}

export { queueKeys };
