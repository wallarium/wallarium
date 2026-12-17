//! Which pages a Web playback wants and which view of the current browser
//! instance each one has (decision `web/views-follow-output-viewports`,
//! "Page"). No browser here: [`super::WebPlayback`] carries the plans out.
use super::WebPage;
use anyhow::{Result, bail};
use std::num::NonZeroU64;
use wlr_web::CefViewport;

/// The number of a page; a playback never issues one twice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct PageNumber(NonZeroU64);

/// An open page of a [`super::WebPlayback`], held by whoever shows it. It is
/// neither `Copy` nor `Clone`: closing the page takes it, so a closed page
/// cannot be named again.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct WebPageId(PageNumber);

impl std::fmt::Display for PageNumber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "web page {}", self.0)
    }
}

impl WebPageId {
    pub(super) fn number(&self) -> PageNumber {
        self.0
    }
}

impl std::fmt::Display for WebPageId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// A refused page close: the page stays open and its number goes back to
/// the caller.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the Shared Web producer opens and closes pages (decision `web/views-follow-output-viewports`); until it does, only tests do"
    )
)]
#[derive(Debug)]
pub(crate) struct ClosePageError {
    pub(crate) page: WebPageId,
    pub(crate) error: anyhow::Error,
}

impl std::fmt::Display for ClosePageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} stays open", self.page)
    }
}

impl std::error::Error for ClosePageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.error.as_ref())
    }
}

/// One wanted page: its viewport and, while the current instance has it, its
/// view there.
pub(super) struct Page {
    /// The set's own record of the number, lent to observers.
    id: WebPageId,
    pub(super) viewport: CefViewport,
    /// The view of the current instance; `None` while the instance recovers
    /// and until the page's view on the recreated one exists.
    pub(super) view: Option<WebPage>,
}

impl Page {
    pub(super) fn number(&self) -> PageNumber {
        self.id.number()
    }
    pub(super) fn id(&self) -> &WebPageId {
        &self.id
    }
    /// The view of the page on the live instance.
    pub(super) fn bound_view(&self) -> Result<&WebPage> {
        match &self.view {
            Some(view) => Ok(view),
            None => bail!("{} has no view of the current browser", self.id),
        }
    }
    /// [`Self::bound_view`] for changes.
    pub(super) fn bound_view_mut(&mut self) -> Result<&mut WebPage> {
        match &mut self.view {
            Some(view) => Ok(view),
            None => bail!("{} has no view of the current browser", self.id),
        }
    }
}

/// How the pages return on a recreated instance, which starts with the one
/// view [`wlr_web::CefViewId::FIRST`].
#[derive(Debug, PartialEq, Eq)]
pub(super) struct RestorePlan {
    /// The first page by number: it takes the first view, resized to its
    /// viewport.
    pub(super) first: (PageNumber, CefViewport),
    /// The other pages in number order, each on a view created for it.
    pub(super) created: Vec<(PageNumber, CefViewport)>,
}

/// The pages a playback wants, in number order, and their views on the
/// current instance. Never empty: the last page closes with the playback.
pub(super) struct PageSet {
    /// The number of the last page opened.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the Shared Web producer opens and closes pages (decision `web/views-follow-output-viewports`); until it does, only tests do"
        )
    )]
    issued: PageNumber,
    pages: Vec<Page>,
}

impl PageSet {
    /// The set of a launched instance: one page on its first view.
    pub(super) fn launched(viewport: CefViewport, view: WebPage) -> (Self, WebPageId) {
        let number = PageNumber(NonZeroU64::MIN);
        let set = Self {
            issued: number,
            pages: vec![Page {
                id: WebPageId(number),
                viewport,
                view: Some(view),
            }],
        };
        (set, WebPageId(number))
    }

    /// Wants another page at `viewport`, without a view yet; its number is
    /// above every number issued before.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the Shared Web producer opens and closes pages (decision `web/views-follow-output-viewports`); until it does, only tests do"
        )
    )]
    pub(super) fn open(&mut self, viewport: CefViewport) -> WebPageId {
        let number = PageNumber(
            self.issued
                .0
                .checked_add(1)
                .expect("a playback opens fewer than 2^64 pages"),
        );
        self.issued = number;
        // Numbers only grow, so the new page goes last.
        self.pages.push(Page {
            id: WebPageId(number),
            viewport,
            view: None,
        });
        WebPageId(number)
    }

    /// Whether `page` may close: it is a page of this set and not its last.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the Shared Web producer opens and closes pages (decision `web/views-follow-output-viewports`); until it does, only tests do"
        )
    )]
    pub(super) fn may_close(&self, page: &WebPageId) -> Result<()> {
        self.get(page.number())?;
        if self.pages.len() == 1 {
            bail!("the last page closes with the playback");
        }
        Ok(())
    }

    /// No longer wants `page`; its view, if any, is the caller's to close
    /// first. Refused as [`Self::may_close`] refuses, changing nothing.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the Shared Web producer opens and closes pages (decision `web/views-follow-output-viewports`); until it does, only tests do"
        )
    )]
    pub(super) fn close(&mut self, page: WebPageId) -> Result<(), ClosePageError> {
        if let Err(error) = self.may_close(&page) {
            return Err(ClosePageError { page, error });
        }
        self.pages.retain(|open| open.id != page);
        Ok(())
    }

    /// The instance went into recovery: no page has a view any more.
    pub(super) fn detach_all(&mut self) {
        for page in &mut self.pages {
            page.view = None;
        }
    }

    /// How to bring every page back on a recreated instance.
    pub(super) fn restore_plan(&self) -> RestorePlan {
        let mut pages = self.pages.iter().map(|page| (page.number(), page.viewport));
        let first = pages
            .next()
            .expect("the set keeps its last page until the playback ends");
        RestorePlan {
            first,
            created: pages.collect(),
        }
    }

    /// `page` has `view` on the current instance.
    pub(super) fn bound(&mut self, page: PageNumber, view: WebPage) -> Result<()> {
        self.get_mut(page)?.view = Some(view);
        Ok(())
    }

    pub(super) fn get(&self, page: PageNumber) -> Result<&Page> {
        match self.pages.iter().find(|open| open.number() == page) {
            Some(open) => Ok(open),
            None => bail!("{page} is not a page of this playback"),
        }
    }

    pub(super) fn get_mut(&mut self, page: PageNumber) -> Result<&mut Page> {
        match self.pages.iter_mut().find(|open| open.number() == page) {
            Some(open) => Ok(open),
            None => bail!("{page} is not a page of this playback"),
        }
    }

    /// The first page by number.
    pub(super) fn first(&self) -> &Page {
        &self.pages[0]
    }

    pub(super) fn len(&self) -> usize {
        self.pages.len()
    }

    /// The number of the page at `index` in number order.
    pub(super) fn number_at(&self, index: usize) -> PageNumber {
        self.pages[index].number()
    }

    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the Shared Web producer opens and closes pages (decision `web/views-follow-output-viewports`); until it does, only tests do"
        )
    )]
    pub(super) fn iter(&self) -> impl Iterator<Item = &Page> {
        self.pages.iter()
    }

    pub(super) fn iter_mut(&mut self) -> impl Iterator<Item = &mut Page> {
        self.pages.iter_mut()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wlr_web::CefViewId;

    fn viewport(width: u32, height: u32, scale120: u32) -> CefViewport {
        CefViewport::new([width, height], scale120).unwrap()
    }

    fn launched() -> (PageSet, WebPageId) {
        PageSet::launched(viewport(128, 128, 120), WebPage::new(CefViewId::FIRST, 1))
    }

    #[test]
    fn page_numbers_are_monotonic_and_not_reused() {
        let (mut set, first) = launched();
        let second = set.open(viewport(96, 64, 240));
        let second_number = second.number();
        assert!(first.number() < second_number);
        set.close(second).unwrap();
        let third = set.open(viewport(96, 64, 240));
        assert!(
            third.number() > second_number,
            "a closed number is not reissued"
        );
        let ids: Vec<_> = set.iter().map(|page| page.number()).collect();
        assert_eq!(ids, [first.number(), third.number()]);
        set.close(first).unwrap();
        let fourth = set.open(viewport(64, 64, 120));
        assert!(fourth.number() > third.number());
        let ids: Vec<_> = set.iter().map(|page| page.number()).collect();
        assert_eq!(ids, [third.number(), fourth.number()], "number order");
    }

    #[test]
    fn the_last_page_does_not_close() {
        let (mut set, first) = launched();
        let refused = set.close(first).unwrap_err();
        assert!(
            format!("{:#}", refused.error).contains("the last page closes with the playback"),
            "{:#}",
            refused.error
        );
        assert_eq!(set.len(), 1, "nothing changed");
        assert_eq!(set.first().id(), &refused.page, "the number goes back");
        assert!(set.first().view.is_some());
        let second = set.open(viewport(96, 64, 240));
        set.close(refused.page).unwrap();
        assert_eq!(set.first().id(), &second);
    }

    #[test]
    fn recovery_restores_every_page_in_number_order() {
        let (mut set, first) = launched();
        let second = set.open(viewport(96, 64, 240));
        set.bound(
            second.number(),
            WebPage::new(CefViewId::FIRST.next().unwrap(), 2),
        )
        .unwrap();
        let third = set.open(viewport(64, 32, 180));
        set.close(second).unwrap();
        set.first().bound_view().unwrap();

        set.detach_all();

        assert!(set.iter().all(|page| page.view.is_none()));
        assert_eq!(
            set.restore_plan(),
            RestorePlan {
                first: (first.number(), viewport(128, 128, 120)),
                created: vec![(third.number(), viewport(64, 32, 180))],
            }
        );
    }

    #[test]
    fn a_page_opened_during_recovery_is_created_after_it() {
        let (mut set, first) = launched();
        set.detach_all();
        let opened = set.open(viewport(96, 64, 240));
        assert!(set.get(opened.number()).unwrap().view.is_none());
        assert_eq!(
            set.restore_plan(),
            RestorePlan {
                first: (first.number(), viewport(128, 128, 120)),
                created: vec![(opened.number(), viewport(96, 64, 240))],
            }
        );
        let view = CefViewId::FIRST.next().unwrap();
        set.bound(opened.number(), WebPage::new(view, 7)).unwrap();
        let bound = set.get(opened.number()).unwrap().bound_view().unwrap();
        assert_eq!((bound.view, bound.generation), (view, 7));
    }

    #[test]
    fn a_page_closed_during_recovery_is_not_recreated() {
        let (mut set, first) = launched();
        let second = set.open(viewport(96, 64, 240));
        let third = set.open(viewport(64, 32, 180));
        set.detach_all();
        set.close(first).unwrap();
        set.close(third).unwrap();
        assert_eq!(
            set.restore_plan(),
            RestorePlan {
                first: (second.number(), viewport(96, 64, 240)),
                created: Vec::new(),
            },
            "the first open page takes the first view"
        );
    }
}
