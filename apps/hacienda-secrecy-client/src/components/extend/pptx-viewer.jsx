import { ReactPptxViewer, usePptxViewerThumbnails } from "@extend-ai/react-pptx";

import { cn } from "@/lib/utils"
import { Button } from "@/components/ui/button"
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu"
import { Input } from "@/components/ui/input"
import {
  ScrollArea as InlineScrollArea,
  ScrollBar,
} from "@/components/ui/scroll-area"
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select"
import { Separator } from "@/components/ui/separator"
import {
  Tooltip,
  TooltipContent,
  TooltipProvider,
  TooltipTrigger,
} from "@/components/ui/tooltip"
import {
  DocumentViewerThumbnailSidebar,
  useElementWidth,
  useInlineThumbnailSidebar,
} from "@/components/extend/document-viewer-sidebar"
import { FileThumbnail } from "@/components/extend/file-thumbnail"
import "@extend-ai/react-pptx/styles.css"

import * as React from "react"
import { useVirtualizer } from "@tanstack/react-virtual"
import { ScrollArea as ScrollAreaPrimitive } from "radix-ui"
import { Ellipsis, Download, Upload, PanelLeft, ChevronLeft, ArrowRight, CircleMinus, CirclePlusIcon, LoaderCircle } from "lucide-react"

const PPTX_MIME_TYPE =
  "application/vnd.openxmlformats-officedocument.presentationml.presentation"
const PPT_MIME_TYPE = "application/vnd.ms-powerpoint"
const DEFAULT_ZOOM = 100
const PPTX_LOADING_INDICATOR_DELAY_MS = 300
const PPTX_THUMBNAIL_WIDTH = 112
const PPTX_THUMBNAIL_LIST_PADDING = 12
const PPTX_THUMBNAIL_ROW_ESTIMATE = 112
const PPTX_THUMBNAIL_PREFETCH_ROWS = 0
const PPTX_THUMBNAIL_FOLLOW_DELAY_MS = 250
const PPTX_SCROLL_TOP_EPSILON_PX = 24
const PPTX_INSTANT_NAVIGATION_TIMEOUT_MS = 250
const PPTX_SMOOTH_NAVIGATION_TIMEOUT_MS = 1000
const ZOOM_OPTIONS = [25, 50, 75, 100, 125, 150, 175, 200, 300, 400]
const ZOOM_MODE_LABELS = {
  "fit-page": "Fit page",
  "fit-width": "Fit width",
  automatic: "Automatic"
}
const PPTX_THUMBNAIL_FOCUS_RING_CLASS =
  "group-focus-visible/pptx-thumbnail-sidebar:ring-2 group-focus-visible/pptx-thumbnail-sidebar:ring-ring group-focus-visible/pptx-thumbnail-sidebar:ring-offset-1 group-focus-visible/pptx-thumbnail-sidebar:ring-offset-background"
function areNumberArraysEqual(
  left,
  right
) {
  return (
    left.length === right.length &&
    left.every((value, index) => value === right[index])
  )
}
function formatPresentationName(fileName, url) {
  if (fileName?.trim()) return fileName
  const pathname = url.split("?")[0] ?? ""
  const rawName = pathname.split("/").pop() ?? "presentation.pptx"
  try {
    return decodeURIComponent(rawName)
  } catch {
    return rawName
  }
}
function ensurePresentationExtension(fileName) {
  const lowerFileName = fileName.toLowerCase()
  return lowerFileName.endsWith(".pptx") || lowerFileName.endsWith(".ppt")
    ? fileName
    : `${fileName}.pptx`
}
function downloadBlob(blob, fileName) {
  const url = URL.createObjectURL(blob)
  const anchor = document.createElement("a")
  anchor.href = url
  anchor.download = fileName
  anchor.rel = "noopener"
  document.body.append(anchor)
  anchor.click()
  anchor.remove()
  window.setTimeout(() => URL.revokeObjectURL(url), 0)
}
async function downloadPresentation({
  file,
  fileName,
  url
}) {
  if (file) {
    downloadBlob(file, ensurePresentationExtension(fileName))
    return
  }
  if (!url) return
  const response = await fetch(url)
  if (!response.ok) {
    throw new Error(`Failed to download presentation (${response.status})`)
  }
  downloadBlob(await response.blob(), ensurePresentationExtension(fileName))
}
function getNextZoom(currentZoom, direction) {
  if (direction > 0) {
    return ZOOM_OPTIONS.find((value) => value > currentZoom) ?? currentZoom
  }
  for (let index = ZOOM_OPTIONS.length - 1; index >= 0; index -= 1) {
    const value = ZOOM_OPTIONS[index]
    if (value < currentZoom) return value
  }
  return currentZoom
}
function isZoomMode(value) {
  return value in ZOOM_MODE_LABELS
}
function useDelayedLoadingIndicator(isLoading, delayMs) {
  const [showSpinner, setShowSpinner] = React.useState(false)
  const [previousIsLoading, setPreviousIsLoading] = React.useState(isLoading)
  if (previousIsLoading !== isLoading) {
    setPreviousIsLoading(isLoading)
    setShowSpinner(false)
  }
  React.useEffect(() => {
    if (!isLoading) return
    const timeoutId = window.setTimeout(() => {
      setShowSpinner(true)
    }, delayMs)
    return () => window.clearTimeout(timeoutId)
  }, [delayMs, isLoading])
  return isLoading && showSpinner
}
function useDebouncedValue(value, delayMs) {
  const [debouncedValue, setDebouncedValue] = React.useState(value)
  React.useEffect(() => {
    const timeoutId = window.setTimeout(() => setDebouncedValue(value), delayMs)
    return () => window.clearTimeout(timeoutId)
  }, [delayMs, value])
  return debouncedValue
}
function ViewerLoadingSurface({
  showSpinner = true
}) {
  return (
    <div className="grid h-full min-h-96 w-full place-items-center bg-background">
      {showSpinner ? <InlineSpinner className="size-4" /> : null}
    </div>
  )
}
function ToolbarTooltip({
  children,
  label
}) {
  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <span className="inline-flex">{children}</span>
      </TooltipTrigger>
      <TooltipContent side="bottom">{label}</TooltipContent>
    </Tooltip>
  )
}
function PptxFileActionsMenu({
  controlsDisabled,
  downloadDisabled,
  isPreparingDownload,
  onDownload,
  onUploadClick,
  showDownloadButton,
  showUploadButton
}) {
  if (!showDownloadButton && !showUploadButton) return null
  return (
    <DropdownMenu>
      <DropdownMenuTrigger asChild>
        <Button
          type="button"
          variant="ghost"
          size="icon-sm"
          aria-label="Open PowerPoint actions"
        >
          <Ellipsis className="size-4" />
        </Button>
      </DropdownMenuTrigger>
      <DropdownMenuContent align="end" className="w-44">
        {showDownloadButton ? (
          <DropdownMenuItem disabled={downloadDisabled} onClick={onDownload}>
            {isPreparingDownload ? (
              <InlineSpinner className="size-4" />
            ) : (
              <Download className="size-4" />
            )}
            Download
          </DropdownMenuItem>
        ) : null}
        {showUploadButton ? (
          <DropdownMenuItem disabled={controlsDisabled} onClick={onUploadClick}>
            <Upload className="size-4" />
            Upload
          </DropdownMenuItem>
        ) : null}
      </DropdownMenuContent>
    </DropdownMenu>
  )
}
function PptxSlideNumberControl({
  activeSlideIndex,
  controlsDisabled,
  onSlideChange,
  slideCount
}) {
  const inputRef = React.useRef(null)
  const displaySlide = slideCount ? activeSlideIndex + 1 : 1
  const [isEditing, setIsEditing] = React.useState(false)
  const [draftSlide, setDraftSlide] = React.useState(() => String(displaySlide))
  React.useEffect(() => {
    if (!isEditing) return
    inputRef.current?.focus()
    inputRef.current?.select()
  }, [isEditing])
  const applySlideDraft = React.useCallback(
    (value) => {
      const parsedSlide = Number(value.trim())
      if (!Number.isInteger(parsedSlide)) return
      const nextSlide = Math.min(
        Math.max(parsedSlide, 1),
        Math.max(slideCount, 1)
      )
      onSlideChange(nextSlide - 1)
    },
    [onSlideChange, slideCount]
  )
  return (
    <div className="flex items-center text-sm whitespace-nowrap text-primary">
      <span>Slide</span>
      {isEditing ? (
        <Input
          ref={inputRef}
          aria-label="Slide number"
          inputMode="numeric"
          pattern="[0-9]*"
          value={draftSlide}
          onBlur={() => setIsEditing(false)}
          onChange={(event) => {
            setDraftSlide(event.target.value)
            applySlideDraft(event.target.value)
          }}
          onKeyDown={(event) => {
            if (event.key === "Enter" || event.key === "Escape") {
              event.currentTarget.blur()
            }
          }}
          className={cn(
            "h-8 px-2.5",
            "mx-1 w-14 min-w-14 rounded-md [&_[data-slot=input]]:text-center"
          )}
        />
      ) : (
        <Button
          type="button"
          variant="ghost"
          size="sm"
          className="font-normal"
          aria-label={`Current slide ${displaySlide}. Edit slide number`}
          disabled={controlsDisabled || !slideCount}
          onClick={() => {
            setDraftSlide(String(displaySlide))
            setIsEditing(true)
          }}
        >
          {displaySlide}
        </Button>
      )}
      <span>of {slideCount || "-"}</span>
    </div>
  );
}
function PptxToolbar({
  activeSlideIndex,
  controlsDisabled,
  isPreparingDownload,
  onDownload,
  onSlideChange,
  onToggleSidebar,
  onUploadClick,
  onZoomChange,
  resolvedZoom,
  showDownloadButton,
  showUploadButton,
  slideCount,
  toolbarActions,
  zoomLevel
}) {
  const canGoPrevious = !controlsDisabled && activeSlideIndex > 0
  const canGoNext =
    !controlsDisabled && slideCount > 0 && activeSlideIndex < slideCount - 1
  const canZoomOut = !controlsDisabled && resolvedZoom > ZOOM_OPTIONS[0]
  const canZoomIn =
    !controlsDisabled && resolvedZoom < ZOOM_OPTIONS[ZOOM_OPTIONS.length - 1]
  const selectValue =
    typeof zoomLevel === "number" ? zoomLevel.toString() : zoomLevel
  const roundedZoom = Number(resolvedZoom.toFixed(2))
  const zoomOptions = ZOOM_OPTIONS.includes(
    roundedZoom
  )
    ? ZOOM_OPTIONS
    : [...ZOOM_OPTIONS, roundedZoom].sort((left, right) => left - right)
  return (
    <div className="flex min-h-12 flex-wrap items-center justify-between gap-2 border-b bg-background px-3 py-2">
      <TooltipProvider>
        <div className="flex min-w-0 flex-wrap items-center gap-1">
          <ToolbarTooltip label="Toggle thumbnails">
            <Button
              type="button"
              variant="ghost"
              size="icon-sm"
              aria-label="Toggle thumbnails"
              disabled={controlsDisabled}
              onClick={onToggleSidebar}
            >
              <PanelLeft className="size-4" />
            </Button>
          </ToolbarTooltip>
          <Separator orientation="vertical" className="mx-1 h-4 self-center" />
          <ToolbarTooltip label="Previous slide">
            <Button
              type="button"
              variant="ghost"
              size="icon-sm"
              aria-label="Previous slide"
              disabled={!canGoPrevious}
              onClick={() => onSlideChange(activeSlideIndex - 1)}
            >
              <ChevronLeft className="size-4" />
            </Button>
          </ToolbarTooltip>
          <PptxSlideNumberControl
            activeSlideIndex={activeSlideIndex}
            controlsDisabled={controlsDisabled}
            onSlideChange={onSlideChange}
            slideCount={slideCount}
          />
          <ToolbarTooltip label="Next slide">
            <Button
              type="button"
              variant="ghost"
              size="icon-sm"
              aria-label="Next slide"
              disabled={!canGoNext}
              onClick={() => onSlideChange(activeSlideIndex + 1)}
            >
              <ArrowRight className="size-4" />
            </Button>
          </ToolbarTooltip>
        </div>
        <div className="ml-auto flex min-w-0 flex-wrap items-center justify-end gap-1">
          <div className="flex flex-none items-center gap-1">
            <ToolbarTooltip label="Zoom out">
              <Button
                type="button"
                variant="ghost"
                size="icon-sm"
                aria-label="Zoom out"
                disabled={!canZoomOut}
                onClick={() => onZoomChange(getNextZoom(resolvedZoom, -1))}
              >
                <CircleMinus className="size-4" />
              </Button>
            </ToolbarTooltip>
            <Select
              value={selectValue}
              onValueChange={(value) => {
                if (value === null) return
                onZoomChange(isZoomMode(value) ? value : Number(value))
              }}
              disabled={controlsDisabled}
            >
              <SelectTrigger
                size="sm"
                className="w-[104px] min-w-[104px]"
                aria-label="Zoom level"
              >
                <SelectValue>{Math.round(resolvedZoom)}%</SelectValue>
              </SelectTrigger>
              <SelectContent
                align="end"
                position={false ? "item-aligned" : "popper"}
              >
                {Object.entries(ZOOM_MODE_LABELS).map(([value, label]) => (
                  <SelectItem key={value} value={value}>
                    {label}
                  </SelectItem>
                ))}
                {zoomOptions.map((value) => (
                  <SelectItem key={value} value={value.toString()}>
                    {value}%
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
            <ToolbarTooltip label="Zoom in">
              <Button
                type="button"
                variant="ghost"
                size="icon-sm"
                aria-label="Zoom in"
                disabled={!canZoomIn}
                onClick={() => onZoomChange(getNextZoom(resolvedZoom, 1))}
              >
                <CirclePlusIcon className="size-4" />
              </Button>
            </ToolbarTooltip>
          </div>
          {toolbarActions ? (
            <>
              <Separator
                orientation="vertical"
                className="mx-1 h-4 self-center"
              />
              {toolbarActions}
            </>
          ) : null}
          {showDownloadButton || showUploadButton ? (
            <Separator
              orientation="vertical"
              className="mx-1 h-4 self-center"
            />
          ) : null}
          <PptxFileActionsMenu
            controlsDisabled={false}
            downloadDisabled={controlsDisabled || isPreparingDownload}
            isPreparingDownload={isPreparingDownload}
            onDownload={onDownload}
            onUploadClick={onUploadClick}
            showDownloadButton={showDownloadButton}
            showUploadButton={showUploadButton}
          />
        </div>
      </TooltipProvider>
    </div>
  )
}
function PptxSidebarThumbnail({
  aspectRatio,
  containerRef,
  displayFileName,
  isActive,
  slideNumber,
  status
}) {
  return (
    <FileThumbnail
      file={{
        name: `${displayFileName} slide ${slideNumber}`,
        type: PPTX_MIME_TYPE,
      }}
      previewAspectRatio={aspectRatio}
      previewClassName="rounded-sm bg-white"
      previewContent={
        <div
          ref={containerRef}
          className="size-full overflow-hidden bg-white [&_[data-rpv-slide-wrapper]]:!m-0"
        />
      }
      isLoading={status !== "ready" && status !== "error"}
      hasError={status === "error"}
      className={cn(
        "w-full rounded-sm border-0 shadow-xs ring-0 transition-shadow duration-150",
        isActive && "shadow-sm"
      )}
    />
  )
}
function PptxThumbnailSidebarList({
  activeSlideIndex,
  displayFileName,
  isLoading,
  onRenderWindowChange,
  onSelectSlide,
  sidebarOpen,
  slideCount,
  thumbnails
}) {
  const viewportRef = React.useRef(null)
  const thumbnailListboxId = React.useId()
  const visibleThumbnails = React.useMemo(
    () => thumbnails.slice(0, slideCount || 0),
    [slideCount, thumbnails]
  )
  const activeDescendantId = visibleThumbnails.length
    ? `${thumbnailListboxId}-slide-${activeSlideIndex + 1}`
    : undefined
  const virtualizer = useVirtualizer({
    count: visibleThumbnails.length,
    estimateSize: () => PPTX_THUMBNAIL_ROW_ESTIMATE,
    getItemKey: (index) => visibleThumbnails[index]?.slide.id ?? index,
    getScrollElement: () => viewportRef.current,
    overscan: 0,
  })
  const virtualItems = virtualizer.getVirtualItems()
  const renderWindowSignature = virtualItems
    .map((virtualRow) => virtualRow.index)
    .join(",")
  const virtualSlideIndexes = React.useMemo(
    () =>
      renderWindowSignature
        ? renderWindowSignature.split(",").map((index) => Number(index))
        : [],
    [renderWindowSignature]
  )
  React.useEffect(() => {
    if (!sidebarOpen || isLoading || !visibleThumbnails.length) {
      onRenderWindowChange({
        prefetchSlideIndexes: [],
        visibleSlideIndexes: [],
      })
      return
    }
    const visibleSlideIndexes = virtualSlideIndexes
    const firstVirtualIndex = virtualSlideIndexes[0] ?? 0
    const lastVirtualIndex =
      virtualSlideIndexes[virtualSlideIndexes.length - 1] ?? firstVirtualIndex
    const firstPrefetchIndex = Math.max(
      0,
      firstVirtualIndex - PPTX_THUMBNAIL_PREFETCH_ROWS
    )
    const lastPrefetchIndex = Math.min(
      visibleThumbnails.length - 1,
      lastVirtualIndex + PPTX_THUMBNAIL_PREFETCH_ROWS
    )
    const visibleSlideIndexSet = new Set(visibleSlideIndexes)
    const prefetchSlideIndexes = []
    for (
      let index = firstPrefetchIndex;
      index <= lastPrefetchIndex;
      index += 1
    ) {
      if (!visibleSlideIndexSet.has(index)) {
        prefetchSlideIndexes.push(index)
      }
    }
    onRenderWindowChange({
      prefetchSlideIndexes,
      visibleSlideIndexes,
    })
  }, [
    isLoading,
    onRenderWindowChange,
    sidebarOpen,
    virtualSlideIndexes,
    visibleThumbnails.length,
  ])
  React.useEffect(() => {
    if (!sidebarOpen || !visibleThumbnails.length) return
    const frameId = window.requestAnimationFrame(() => {
      virtualizer.scrollToIndex(
        Math.min(activeSlideIndex, visibleThumbnails.length - 1),
        { align: "auto" }
      )
    })
    return () => window.cancelAnimationFrame(frameId)
  }, [activeSlideIndex, sidebarOpen, virtualizer, visibleThumbnails.length])
  const handleKeyDown = React.useCallback(
    (event) => {
      if (slideCount < 1) return
      let nextSlideIndex = null
      if (event.key === "ArrowDown") {
        nextSlideIndex = Math.min(slideCount - 1, activeSlideIndex + 1)
      } else if (event.key === "ArrowUp") {
        nextSlideIndex = Math.max(0, activeSlideIndex - 1)
      } else if (event.key === "Home") {
        nextSlideIndex = 0
      } else if (event.key === "End") {
        nextSlideIndex = slideCount - 1
      }
      if (nextSlideIndex === null) return
      event.preventDefault()
      onSelectSlide(nextSlideIndex)
    },
    [activeSlideIndex, onSelectSlide, slideCount]
  )
  return (
    <InlineScrollArea2
      className="h-full"
      scrollFade
      viewportClassName="group/pptx-thumbnail-sidebar focus-visible:ring-0 focus-visible:ring-offset-0"
      viewportProps={{
        "aria-activedescendant": activeDescendantId,
        "aria-busy": isLoading || undefined,
        "aria-label": "PowerPoint slides",
        onKeyDown: handleKeyDown,
        onMouseDown: (event) => {
          event.currentTarget.focus({ preventScroll: true })
        },
        role: "listbox",
        tabIndex: 0,
      }}
      viewportRef={viewportRef}
    >
      {isLoading ? (
        <div className="p-4">
          <div className="mx-auto aspect-video w-28 overflow-hidden rounded-sm bg-background shadow-xs">
            <div className="h-full animate-pulse bg-muted" />
          </div>
          <div className="mx-auto mt-3 h-3 w-10 rounded-full bg-muted" />
        </div>
      ) : visibleThumbnails.length ? (
        <div
          className="relative"
          style={{
            height:
              virtualizer.getTotalSize() + PPTX_THUMBNAIL_LIST_PADDING * 2,
          }}
        >
          {virtualItems.map((virtualRow) => {
            const thumbnail = visibleThumbnails[virtualRow.index]
            if (!thumbnail) return null
            const isActive = thumbnail.slideIndex === activeSlideIndex
            return (
              <div
                key={virtualRow.key}
                ref={virtualizer.measureElement}
                data-index={virtualRow.index}
                className={cn(
                  "absolute top-0 right-2 left-2 pb-2 [contain:layout_paint_style]",
                  isActive && "z-10"
                )}
                style={{
                  transform: `translateY(${virtualRow.start + PPTX_THUMBNAIL_LIST_PADDING}px)`,
                }}
              >
                <div
                  id={`${thumbnailListboxId}-slide-${thumbnail.slideNumber}`}
                  role="option"
                  aria-current={isActive ? "page" : undefined}
                  aria-label={`Slide ${thumbnail.slideNumber}`}
                  aria-posinset={thumbnail.slideNumber}
                  aria-selected={isActive}
                  aria-setsize={slideCount}
                  className={cn(
                    "flex h-auto w-full cursor-default flex-col items-center gap-2 rounded-md p-2 text-xs transition-colors outline-none select-none hover:bg-sidebar-accent",
                    isActive
                      ? "bg-sidebar-accent text-foreground"
                      : "text-muted-foreground",
                    isActive && PPTX_THUMBNAIL_FOCUS_RING_CLASS
                  )}
                  onClick={() => onSelectSlide(thumbnail.slideIndex)}
                >
                  <PptxSidebarThumbnail
                    aspectRatio={thumbnail.aspectRatio}
                    containerRef={thumbnail.containerRef}
                    displayFileName={displayFileName}
                    isActive={isActive}
                    slideNumber={thumbnail.slideNumber}
                    status={thumbnail.status}
                  />
                  {thumbnail.slideNumber}
                </div>
              </div>
            )
          })}
        </div>
      ) : null}
    </InlineScrollArea2>
  )
}
function PptxThumbnailSidebarContent({
  activeSlideIndex,
  controller,
  displayFileName,
  isLoading,
  onSelectSlide,
  sidebarOpen,
  slideCount
}) {
  const [renderWindow, setRenderWindow] =
    React.useState({
      prefetchSlideIndexes: [],
      visibleSlideIndexes: [],
    })
  const thumbnailOptions = React.useMemo(
    () => ({
      renderWindow,
      resolution: {
        maxHeight: Math.round(PPTX_THUMBNAIL_WIDTH * 0.75),
        maxWidth: PPTX_THUMBNAIL_WIDTH,
      },
    }),
    [renderWindow]
  )
  const { thumbnails } = usePptxViewerThumbnails(controller, thumbnailOptions)
  const handleRenderWindowChange = React.useCallback(
    (nextWindow) => {
      setRenderWindow((currentWindow) => {
        const currentVisible = currentWindow.visibleSlideIndexes ?? []
        const nextVisible = nextWindow.visibleSlideIndexes ?? []
        const currentPrefetch = currentWindow.prefetchSlideIndexes ?? []
        const nextPrefetch = nextWindow.prefetchSlideIndexes ?? []
        if (
          areNumberArraysEqual(currentVisible, nextVisible) &&
          areNumberArraysEqual(currentPrefetch, nextPrefetch)
        ) {
          return currentWindow
        }
        return nextWindow
      })
    },
    []
  )
  return (
    <PptxThumbnailSidebarList
      activeSlideIndex={activeSlideIndex}
      displayFileName={displayFileName}
      isLoading={isLoading}
      onRenderWindowChange={handleRenderWindowChange}
      onSelectSlide={onSelectSlide}
      sidebarOpen={sidebarOpen}
      slideCount={slideCount}
      thumbnails={thumbnails}
    />
  )
}
export function PptxViewerPreview({
  className,
  defaultThumbnailSidebarOpen = false,
  defaultZoom = DEFAULT_ZOOM,
  fileName,
  initialSlide = 1,
  showDownload = true,
  showToolbar = true,
  showUpload = true,
  src,
  toolbarActions
}) {
  const fileInputRef = React.useRef(null)
  const [viewerShellRef, viewerShellWidth] = useElementWidth()
  const requestedInitialSlideIndex = Math.max(0, Math.round(initialSlide) - 1)
  const [viewportElement, setViewportElement] =
    React.useState(null)
  const [uploadedPresentation, setUploadedPresentation] =
    React.useState(null)
  const [sidebarOpen, setSidebarOpen] = React.useState(
    defaultThumbnailSidebarOpen
  )
  const [thumbnailSidebarMounted, setThumbnailSidebarMounted] = React.useState(
    defaultThumbnailSidebarOpen
  )
  const [activeSlideIndex, setActiveSlideIndex] = React.useState(
    requestedInitialSlideIndex
  )
  const [zoomLevel, setZoomLevel] = React.useState(defaultZoom)
  const [resolvedZoom, setResolvedZoom] = React.useState(() =>
    typeof defaultZoom === "number" ? defaultZoom : DEFAULT_ZOOM
  )
  const [slideCount, setSlideCount] = React.useState(0)
  const [isLoading, setIsLoading] = React.useState(Boolean(src))
  const [loadError, setLoadError] = React.useState()
  const [isPreparingDownload, setIsPreparingDownload] = React.useState(false)
  const [controller, setController] =
    React.useState(null)
  const sidebarInline = useInlineThumbnailSidebar(viewerShellWidth)
  const activeUploadedPresentation =
    uploadedPresentation?.sourceUrl === src ? uploadedPresentation : null
  const source =
    activeUploadedPresentation?.file ?? src
  const sourceIdentity = activeUploadedPresentation?.identity ?? src ?? ""
  const hasPresentation = Boolean(source)
  const displayFileName = React.useMemo(
    () =>
      activeUploadedPresentation?.file.name ??
      (src
        ? formatPresentationName(fileName, src)
        : (fileName ?? "presentation.pptx")),
    [activeUploadedPresentation?.file.name, fileName, src]
  )
  const thumbnailSidebarVisible = Boolean(sidebarOpen && hasPresentation)
  const sidebarActiveSlideIndex = useDebouncedValue(
    activeSlideIndex,
    PPTX_THUMBNAIL_FOLLOW_DELAY_MS
  )
  const controlsDisabled = !hasPresentation || isLoading || Boolean(loadError)
  const shouldShowLoadingSpinner = useDelayedLoadingIndicator(
    isLoading,
    PPTX_LOADING_INDICATOR_DELAY_MS
  )
  const virtualization = React.useMemo(
    () => ({
      enabled: true,
      overscanViewport: 0.75,
      scrollElement: viewportElement,
    }),
    [viewportElement]
  )
  const pendingSlideNavigationRef = React.useRef(null)
  const cancelPendingSlideNavigation = React.useCallback(() => {
    const pendingNavigation = pendingSlideNavigationRef.current
    if (pendingNavigation) {
      window.clearTimeout(pendingNavigation.timeoutId)
      pendingSlideNavigationRef.current = null
    }
  }, [])
  if (thumbnailSidebarVisible && !thumbnailSidebarMounted) {
    setThumbnailSidebarMounted(true)
  }
  const [previousSource, setPreviousSource] = React.useState({
    sourceIdentity,
    defaultZoom,
  })
  if (
    previousSource.sourceIdentity !== sourceIdentity ||
    previousSource.defaultZoom !== defaultZoom
  ) {
    setPreviousSource({ sourceIdentity, defaultZoom })
    setSlideCount(0)
    setZoomLevel(defaultZoom)
    setResolvedZoom(
      typeof defaultZoom === "number" ? defaultZoom : DEFAULT_ZOOM
    )
    setLoadError(undefined)
    setIsLoading(Boolean(sourceIdentity))
  }
  React.useEffect(() => {
    cancelPendingSlideNavigation()
    viewportElement?.scrollTo({ top: 0, left: 0 })
  }, [
    cancelPendingSlideNavigation,
    defaultZoom,
    sourceIdentity,
    viewportElement,
  ])
  React.useEffect(
    () => cancelPendingSlideNavigation,
    [cancelPendingSlideNavigation]
  )
  const [initialSlideSource, setInitialSlideSource] = React.useState({
    sourceIdentity,
    requestedInitialSlideIndex,
  })
  if (
    initialSlideSource.sourceIdentity !== sourceIdentity ||
    initialSlideSource.requestedInitialSlideIndex !== requestedInitialSlideIndex
  ) {
    setInitialSlideSource({ sourceIdentity, requestedInitialSlideIndex })
    setActiveSlideIndex(requestedInitialSlideIndex)
  }
  React.useEffect(() => {
    if (controller?.isReady()) {
      void controller.goToSlide(requestedInitialSlideIndex, {
        behavior: "instant",
        block: "center",
      })
    }
  }, [requestedInitialSlideIndex, sourceIdentity, controller])
  const navigateToSlide = React.useCallback(
    (nextSlideIndex, behavior) => {
      const normalizedSlideIndex = Math.min(
        Math.max(0, Math.round(nextSlideIndex)),
        Math.max(0, slideCount - 1)
      )
      const resolvedBehavior =
        behavior === "smooth" &&
        window.matchMedia("(prefers-reduced-motion: reduce)").matches
          ? "instant"
          : behavior
      cancelPendingSlideNavigation()
      const timeoutId = window.setTimeout(
        () => {
          const pendingNavigation = pendingSlideNavigationRef.current
          if (pendingNavigation?.targetIndex !== normalizedSlideIndex) return
          pendingSlideNavigationRef.current = null
          setActiveSlideIndex(normalizedSlideIndex)
        },
        resolvedBehavior === "smooth"
          ? PPTX_SMOOTH_NAVIGATION_TIMEOUT_MS
          : PPTX_INSTANT_NAVIGATION_TIMEOUT_MS
      )
      pendingSlideNavigationRef.current = {
        hasObservedIntermediateSlide: false,
        targetIndex: normalizedSlideIndex,
        timeoutId,
      }
      setActiveSlideIndex(normalizedSlideIndex)
      void controller?.goToSlide(normalizedSlideIndex, {
        behavior: resolvedBehavior,
        block: "center",
      })
    },
    [cancelPendingSlideNavigation, slideCount, controller]
  )
  const handleSlideChange = React.useCallback(
    (nextSlideIndex) => navigateToSlide(nextSlideIndex, "smooth"),
    [navigateToSlide]
  )
  const handleThumbnailSlideChange = React.useCallback(
    (nextSlideIndex) => navigateToSlide(nextSlideIndex, "instant"),
    [navigateToSlide]
  )
  const handleViewerSlideChange = React.useCallback(
    (nextSlideIndex) => {
      const pendingNavigation = pendingSlideNavigationRef.current
      if (pendingNavigation) {
        if (nextSlideIndex !== pendingNavigation.targetIndex) {
          pendingNavigation.hasObservedIntermediateSlide = true
          return
        }
        // The controller reports the destination immediately, before the smooth
        // scroll starts. Keep the destination authoritative until the scroll
        // observer has crossed an intermediate slide and reports it again.
        if (!pendingNavigation.hasObservedIntermediateSlide) return
        window.clearTimeout(pendingNavigation.timeoutId)
        pendingSlideNavigationRef.current = null
      }
      React.startTransition(() => {
        setActiveSlideIndex((currentSlideIndex) =>
          currentSlideIndex === nextSlideIndex
            ? currentSlideIndex
            : nextSlideIndex
        )
      })
    },
    []
  )
  const syncFirstSlideAtViewportTop = React.useCallback(
    (viewport) => {
      if (viewport.scrollTop > PPTX_SCROLL_TOP_EPSILON_PX) return
      setActiveSlideIndex((currentSlideIndex) =>
        currentSlideIndex === 0 ? currentSlideIndex : 0
      )
      if (!isLoading && controller && controller.getSlideIndex() !== 0) {
        void controller.goToSlide(0, {
          behavior: "instant",
          block: "start",
        })
      }
    },
    [isLoading, controller]
  )
  const handleViewerUserScrollIntent = React.useCallback(
    (event) => {
      const viewport = event.currentTarget
      // Stop an in-flight native smooth scroll before manual wheel, touch,
      // pointer, or keyboard input takes ownership of the viewport.
      viewport.scrollTo({
        behavior: "instant",
        left: viewport.scrollLeft,
        top: viewport.scrollTop,
      })
      cancelPendingSlideNavigation()
      syncFirstSlideAtViewportTop(viewport)
    },
    [cancelPendingSlideNavigation, syncFirstSlideAtViewportTop]
  )
  const handleViewerScroll = React.useCallback(
    (event) => {
      if (pendingSlideNavigationRef.current) return
      syncFirstSlideAtViewportTop(event.currentTarget)
    },
    [syncFirstSlideAtViewportTop]
  )
  const handleViewerKeyDown = React.useCallback(
    (event) => {
      if (
        event.key === "ArrowDown" ||
        event.key === "ArrowUp" ||
        event.key === "End" ||
        event.key === "Home" ||
        event.key === "PageDown" ||
        event.key === "PageUp" ||
        event.key === " " ||
        event.key === "Spacebar"
      ) {
        handleViewerUserScrollIntent(event)
      }
    },
    [handleViewerUserScrollIntent]
  )
  const handleLoad = React.useCallback((presentation) => {
    const nextSlideCount = presentation.document.slides.length
    setSlideCount(nextSlideCount)
    setActiveSlideIndex((currentSlideIndex) =>
      Math.min(currentSlideIndex, Math.max(0, nextSlideCount - 1))
    )
    setLoadError(undefined)
  }, [])
  const handleReady = React.useCallback(() => {
    setIsLoading(false)
  }, [])
  const handleZoomChange = React.useCallback((state) => {
    setZoomLevel(state.level)
    setResolvedZoom(state.resolvedZoom)
  }, [])
  const handleError = React.useCallback((error) => {
    setLoadError(error.message)
    setIsLoading(false)
  }, [])
  const handleDownload = React.useCallback(async () => {
    if (isPreparingDownload || !source) return
    setIsPreparingDownload(true)
    try {
      await downloadPresentation({
        file: activeUploadedPresentation?.file,
        fileName: displayFileName,
        url: activeUploadedPresentation ? undefined : src,
      })
    } catch (error) {
      console.error(error)
    } finally {
      setIsPreparingDownload(false)
    }
  }, [
    activeUploadedPresentation,
    displayFileName,
    isPreparingDownload,
    source,
    src,
  ])
  async function handleUpload(event) {
    const file = event.target.files?.[0]
    event.target.value = ""
    if (!file) return
    setUploadedPresentation({
      file,
      identity: `${file.name}-${file.size}-${file.lastModified}`,
      sourceUrl: src,
    })
  }
  return (
    <div
      className={cn(
        "flex h-[640px] min-h-0 flex-col overflow-hidden bg-background",
        className
      )}
    >
      <input
        ref={fileInputRef}
        type="file"
        accept={`.ppt,.pptx,${PPT_MIME_TYPE},${PPTX_MIME_TYPE}`}
        className="hidden"
        onChange={handleUpload}
      />
      {showToolbar ? (
        <PptxToolbar
          activeSlideIndex={activeSlideIndex}
          controlsDisabled={controlsDisabled}
          isPreparingDownload={isPreparingDownload}
          onDownload={handleDownload}
          onSlideChange={handleSlideChange}
          onToggleSidebar={() => setSidebarOpen((open) => !open)}
          onUploadClick={() => fileInputRef.current?.click()}
          onZoomChange={setZoomLevel}
          resolvedZoom={resolvedZoom}
          showDownloadButton={showDownload}
          showUploadButton={showUpload}
          slideCount={slideCount}
          toolbarActions={toolbarActions}
          zoomLevel={zoomLevel}
        />
      ) : null}
      <div
        ref={viewerShellRef}
        className="relative flex min-h-0 flex-1 overflow-hidden bg-background"
      >
        <DocumentViewerThumbnailSidebar
          inline={sidebarInline}
          open={thumbnailSidebarVisible}
        >
          {thumbnailSidebarMounted && hasPresentation ? (
            <PptxThumbnailSidebarContent
              activeSlideIndex={sidebarActiveSlideIndex}
              controller={controller}
              displayFileName={displayFileName}
              isLoading={isLoading}
              onSelectSlide={handleThumbnailSlideChange}
              sidebarOpen={thumbnailSidebarVisible}
              slideCount={slideCount}
            />
          ) : null}
        </DocumentViewerThumbnailSidebar>
        <InlineScrollArea2
          className="min-h-0 flex-1 bg-background"
          viewportClassName="p-0"
          viewportProps={{
            "aria-label": "PowerPoint presentation",
            onKeyDown: handleViewerKeyDown,
            onPointerDown: handleViewerUserScrollIntent,
            onScroll: handleViewerScroll,
            onTouchStart: handleViewerUserScrollIntent,
            onWheel: handleViewerUserScrollIntent,
            tabIndex: 0,
          }}
          viewportRef={setViewportElement}
        >
          {!source ? (
            <div className="grid h-full min-h-96 place-items-center p-6 text-center">
              <div className="max-w-md rounded-lg border bg-background p-4 text-sm shadow-xs">
                <div className="font-medium">
                  Upload a PowerPoint presentation to preview
                </div>
                <div className="mt-1 text-muted-foreground">
                  Pass a PPTX URL with the <code>src</code> prop or upload a
                  PPTX or legacy PPT file.
                </div>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  className="mt-4"
                  onClick={() => fileInputRef.current?.click()}
                >
                  <Upload className="size-4" />
                  Upload PowerPoint
                </Button>
              </div>
            </div>
          ) : (
            <ReactPptxViewer
              key={sourceIdentity}
              ref={setController}
              source={source}
              mode="continuous"
              initialSlide={requestedInitialSlideIndex}
              zoom={zoomLevel}
              height="100%"
              showToolbar={false}
              showThumbnails={false}
              virtualization={virtualization}
              className="min-h-full !border-0 !bg-background [&_.rpv-stage]:min-h-full [&_.rpv-stage]:!bg-background [&_.rpv-status]:!bg-background [&_.rpv-workspace]:min-h-full [&_[data-rpv-list-item]]:[contain:layout_paint_style]"
              viewportClassName="!min-h-full !px-4 !py-6"
              renderLoading={() => (
                <ViewerLoadingSurface showSpinner={shouldShowLoadingSpinner} />
              )}
              renderError={(error) => (
                <div className="grid h-full min-h-96 place-items-center p-6 text-center">
                  <div className="max-w-md rounded-lg border bg-background p-4 text-sm text-destructive shadow-xs">
                    <div className="font-medium">
                      Unable to display PowerPoint
                    </div>
                    <div className="mt-1 text-muted-foreground">
                      {error.message}
                    </div>
                  </div>
                </div>
              )}
              emptyState={
                <div className="text-sm text-muted-foreground">
                  This presentation has no slides.
                </div>
              }
              onLoad={handleLoad}
              onReady={handleReady}
              onError={handleError}
              onSlideChange={handleViewerSlideChange}
              onZoomChange={handleZoomChange}
            />
          )}
        </InlineScrollArea2>
      </div>
    </div>
  )
}
function InlineScrollArea2({
  className,
  children,
  orientation = "both",
  scrollFade = false,
  scrollbarGutter = false,
  scrollbarOverflowOnly = false,
  viewportClassName,
  viewportProps,
  viewportRef,
  ...props
}) {
  const localViewportRef = React.useRef(null)
  const {
    className: viewportPropsClassName,
    ref: viewportPropsRef,
    style: viewportStyle,
    ...resolvedViewportProps
  } = viewportProps ?? {}
  const resolvedViewportStyle = { ...viewportStyle }
  delete resolvedViewportStyle.overflow
  const composedViewportRef = React.useMemo(
    () => InlineComposeRefs(localViewportRef, viewportPropsRef, viewportRef),
    [viewportPropsRef, viewportRef]
  )

  React.useEffect(() => {
    const viewport = localViewportRef.current
    if (!viewport || !scrollFade) return
    const updateOverflow = () => {
      const x = Math.abs(viewport.scrollLeft)
      const y = Math.max(0, viewport.scrollTop)
      const overflow = {
        "x-start": x,
        "x-end": Math.max(0, viewport.scrollWidth - viewport.clientWidth - x),
        "y-start": y,
        "y-end": Math.max(0, viewport.scrollHeight - viewport.clientHeight - y),
      }
      for (const [edge, value] of Object.entries(overflow)) {
        viewport.style.setProperty(
          `--scroll-area-overflow-${edge}`,
          `${value}px`
        )
      }
    }
    const observer = new ResizeObserver(updateOverflow)
    observer.observe(viewport)
    if (viewport.firstElementChild) observer.observe(viewport.firstElementChild)
    viewport.addEventListener("scroll", updateOverflow, { passive: true })
    updateOverflow()
    return () => {
      observer.disconnect()
      viewport.removeEventListener("scroll", updateOverflow)
    }
  }, [scrollFade])

  if (
    !viewportProps &&
    !viewportRef &&
    !viewportClassName &&
    !scrollFade &&
    !scrollbarGutter &&
    !scrollbarOverflowOnly
  ) {
    return (
      <InlineScrollArea
        {...props}
        className={cn(
          "size-full min-h-0",
          orientation === "horizontal" &&
            "[&>[data-orientation=vertical]]:hidden",
          className
        )}
      >
        {children}
        {orientation !== "vertical" ? (
          <ScrollBar orientation="horizontal" />
        ) : null}
      </InlineScrollArea>
    )
  }

  return (
    <ScrollAreaPrimitive.Root
      type={scrollbarOverflowOnly ? "auto" : "hover"}
      data-slot="scroll-area"
      className={cn("size-full min-h-0 overflow-hidden", className)}
      {...props}
    >
      <ScrollAreaPrimitive.Viewport
        {...resolvedViewportProps}
        style={resolvedViewportStyle}
        ref={composedViewportRef}
        data-slot="scroll-area-viewport"
        className={cn(
          "h-full w-full rounded-[inherit] outline-none focus-visible:ring-2 focus-visible:ring-ring",
          scrollFade &&
            "mask-t-from-[calc(100%-min(var(--fade-size),var(--scroll-area-overflow-y-start)))] mask-r-from-[calc(100%-min(var(--fade-size),var(--scroll-area-overflow-x-end)))] mask-b-from-[calc(100%-min(var(--fade-size),var(--scroll-area-overflow-y-end)))] mask-l-from-[calc(100%-min(var(--fade-size),var(--scroll-area-overflow-x-start)))] [--fade-size:1.5rem]",
          scrollbarGutter && orientation !== "vertical" && "pb-3.5",
          scrollbarGutter && orientation !== "horizontal" && "pe-3.5",
          viewportPropsClassName,
          viewportClassName
        )}
      >
        {children}
      </ScrollAreaPrimitive.Viewport>
      {orientation !== "horizontal" ? (
        <ScrollBar orientation="vertical" />
      ) : null}
      {orientation !== "vertical" ? (
        <ScrollBar orientation="horizontal" />
      ) : null}
      {orientation === "both" ? <ScrollAreaPrimitive.Corner /> : null}
    </ScrollAreaPrimitive.Root>
  )
}
function InlineComposeRefs(...refs) {
  return (node) => {
    for (const ref of refs) {
      if (!ref) continue
      if (typeof ref === "function") ref(node)
      else ref.current = node
    }
  };
}
function InlineSpinner({
  className,
  ...props
}) {
  return (
    <LoaderCircle role="status" aria-label="Loading" className={cn("size-4 animate-spin", className)} {...props} />
  )
}
