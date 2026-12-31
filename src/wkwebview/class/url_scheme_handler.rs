// Copyright 2020-2024 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

use std::{
  borrow::Cow,
  cell::{Cell, RefCell},
  collections::BTreeSet,
  ffi::{CStr, CString, c_char},
  panic::AssertUnwindSafe,
  ptr::{self, NonNull},
  rc::Rc,
};

use block2::RcBlock;
use dispatch2::{DispatchQueue, MainThreadBound};
use http::{
  HeaderMap, Method, Request, Response as HttpResponse, StatusCode,
  header::{CONTENT_LENGTH, CONTENT_TYPE, LOCATION},
};
use objc2::{
  AllocAnyThread, ClassType, MainThreadMarker, MainThreadOnly, Message, msg_send,
  rc::Retained,
  runtime::{AnyClass, AnyObject, Bool, ClassBuilder, ProtocolObject, Sel},
  sel,
};
use objc2_foundation::{
  NSData, NSError, NSHTTPURLResponse, NSMutableDictionary, NSMutableURLRequest, NSObject, NSString,
  NSURL, NSURLErrorBadServerResponse, NSURLErrorDomain, NSURLRequest,
};
use objc2_web_kit::{WKURLSchemeHandler, WKURLSchemeTask};

use crate::{RequestAsyncResponder, WryWebView, wkwebview::WEBVIEW_STATE};
use task::Task;

type ProtocolFn =
  Rc<dyn Fn(crate::WebViewId, Request<Vec<u8>>, RequestAsyncResponder) + Send + Sync>;

/// Redirects followed within one task. Past this, the `3xx` response is delivered as-is.
const MAX_REDIRECTS: u8 = 20;

pub fn create(name: &str) -> &AnyClass {
  unsafe {
    // Include the address of WEBVIEW_STATE in the class name so that each dylib in the process
    // gets its own ObjC class with method pointers into its own code and data segments.
    let unique_id = std::ptr::addr_of!(WEBVIEW_STATE) as usize;
    let scheme_name = format!("{name}URLSchemeHandler_{unique_id:x}\0");
    let scheme_name = CStr::from_bytes_with_nul(scheme_name.as_bytes()).unwrap();
    let cls = ClassBuilder::new(scheme_name, NSObject::class());
    match cls {
      Some(mut cls) => {
        cls.add_ivar::<*mut c_char>(c"webview_id");
        cls.add_ivar::<usize>(c"protocol_index");
        cls.add_method(
          objc2::sel!(webView:startURLSchemeTask:),
          start_task as extern "C" fn(_, _, _, _),
        );
        cls.add_method(
          objc2::sel!(webView:stopURLSchemeTask:),
          stop_task as extern "C" fn(_, _, _, _),
        );
        cls.add_method(objc2::sel!(dealloc), dealloc as extern "C" fn(_, _));
        cls.register()
      }
      None => AnyClass::get(scheme_name).expect("Failed to get the class definition"),
    }
  }
}

/// The handler a scheme handler instance serves: looked up again for each redirect, so a
/// redirect after the webview is dropped is not served.
#[derive(Clone)]
struct Route {
  webview_id: String,
  protocol_index: usize,
}

impl Route {
  fn function(&self) -> Option<ProtocolFn> {
    WEBVIEW_STATE
      .read()
      .unwrap()
      .get(&self.webview_id)
      .and_then(|v| v.protocol_ptrs.get(self.protocol_index))
      .cloned()
  }
}

// Task handler for custom protocol
extern "C" fn start_task(
  this: &AnyObject,
  _sel: objc2::runtime::Sel,
  webview: &WryWebView,
  task: &ProtocolObject<dyn WKURLSchemeTask>,
) {
  #[cfg(feature = "tracing")]
  let span =
    tracing::info_span!(parent: None, "wry::custom_protocol::handle", uri = tracing::field::Empty)
      .entered();

  let ivar = this.class().instance_variable(c"webview_id").unwrap();
  // Owned copy: the handler frees the ivar's string on dealloc, and the responder below may
  // outlive this call.
  let webview_id = unsafe {
    let webview_id_ptr: *mut c_char = *ivar.load(this);
    CStr::from_ptr(webview_id_ptr)
      .to_str()
      .ok()
      .unwrap_or_default()
      .to_owned()
  };

  let ivar = this.class().instance_variable(c"protocol_index").unwrap();
  let protocol_index: usize = unsafe { *ivar.load(this) };

  let route = Route {
    webview_id,
    protocol_index,
  };

  let Some(function) = route.function() else {
    #[cfg(feature = "tracing")]
    tracing::warn!(
      "Either WebView or WebContext instance is dropped! This handler shouldn't be called."
    );
    return;
  };

  // Get url request
  let request = unsafe { task.request() };
  let Some(url) = request.URL() else {
    return;
  };

  #[cfg(feature = "tracing")]
  if let Some(uri) = url.absoluteString() {
    span.record("uri", uri.to_string());
  }

  let body = read_body(&request);
  let http_request = to_http_request(&request, body);

  let mtm = webview.mtm();
  let task = Task::start(mtm, task);
  match http_request {
    Some(http_request) => dispatch(route, function, task, url, http_request, MAX_REDIRECTS),
    None => respond(mtm, task, &url, not_found()),
  }
}

/// Calls the handler with `request` and delivers its response to the task, following redirects.
fn dispatch(
  route: Route,
  function: ProtocolFn,
  task: Task,
  url: Retained<NSURL>,
  request: Request<Vec<u8>>,
  redirects_left: u8,
) {
  let original = (
    request.method().clone(),
    request.headers().clone(),
    request.body().clone(),
  );
  let webview_id = route.webview_id.clone();
  let responder: Box<dyn FnOnce(HttpResponse<Cow<'static, [u8]>>) + Send> =
    Box::new(move |sent_response| {
      #[cfg(feature = "tracing")]
      let span = tracing::info_span!("wry::custom_protocol::call_handler"); // create before moving threads
      on_main(move |mtm| {
        #[cfg(feature = "tracing")]
        let _span = span.entered();

        match redirect_target(&url, &sent_response) {
          Some(new_url) if redirects_left > 0 => redirect(
            mtm,
            route,
            task,
            &url,
            sent_response,
            new_url,
            original,
            redirects_left - 1,
          ),
          _ => respond(mtm, task, &url, sent_response),
        }
      })
    });

  #[cfg(feature = "tracing")]
  let _span = tracing::info_span!("wry::custom_protocol::call_handler").entered();

  function(&webview_id, request, RequestAsyncResponder { responder });
}

/// Delivers `sent_response` for `url` and finishes the task.
fn respond(
  mtm: MainThreadMarker,
  task: Task,
  url: &NSURL,
  sent_response: HttpResponse<Cow<'_, [u8]>>,
) {
  match webkit_response(url, sent_response) {
    Some((response, body)) => task.respond(mtm, &response, &body),
    None => {
      #[cfg(feature = "tracing")]
      tracing::error!(
        ?url,
        "Couldn't convert the custom protocol response for WebKit, failing the request"
      );
      task.error(mtm)
    }
  }
}

/// The URL a `3xx` response redirects to, if WebKit can follow it within the task:
/// it has a valid `Location` with the same scheme as `url`.
fn redirect_target(url: &NSURL, response: &HttpResponse<Cow<'_, [u8]>>) -> Option<Retained<NSURL>> {
  if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
    return None;
  }
  let location = response.headers().get(LOCATION)?.to_str().ok()?;
  let new_url =
    NSURL::URLWithString_relativeToURL(&NSString::from_str(location), Some(url))?.absoluteURL()?;

  let scheme = |url: &NSURL| url.scheme().map(|s| s.to_string().to_ascii_lowercase());
  (scheme(&new_url)? == scheme(url)?).then_some(new_url)
}

/// Tells WebKit that the task was redirected to `new_url`, then serves the new request
/// with the same handler on the same task.
///
/// Uses `-[WKURLSchemeTask _willPerformRedirection:newRequest:completionHandler:]`, or the older
/// `_didPerformRedirection:newRequest:` (both private WebKit API). Without either, the `3xx`
/// response is delivered as-is.
#[allow(clippy::too_many_arguments)]
fn redirect(
  mtm: MainThreadMarker,
  route: Route,
  task: Task,
  url: &NSURL,
  response: HttpResponse<Cow<'_, [u8]>>,
  new_url: Retained<NSURL>,
  (method, headers, body): (Method, HeaderMap, Vec<u8>),
  redirects_left: u8,
) {
  // WebKit stopped the task: nothing to tell it.
  let Some(wk_task) = task.live(mtm).map(|t| t.retain()) else {
    return;
  };
  let Some(ns_response) = ns_response(url, &response) else {
    return respond(mtm, task, url, response);
  };

  let (method, headers, body) = redirected_request(response.status(), method, headers, body);
  let ns_request = NSMutableURLRequest::requestWithURL(&new_url);
  ns_request.setHTTPMethod(&NSString::from_str(method.as_str()));
  for (name, value) in &headers {
    if let Ok(value) = value.to_str() {
      ns_request.addValue_forHTTPHeaderField(
        &NSString::from_str(value),
        &NSString::from_str(name.as_str()),
      );
    }
  }

  if responds_to(
    &wk_task,
    sel!(_willPerformRedirection:newRequest:completionHandler:),
  ) {
    let pending = Cell::new(Some((route, task, body)));
    let completion = RcBlock::new(move |final_request: *mut NSURLRequest| {
      let Some((route, task, body)) = pending.take() else {
        return;
      };
      // SAFETY: WebKit passes a valid request, or null when the load was cancelled.
      let Some(final_request) = (unsafe { final_request.as_ref() }) else {
        return;
      };
      let Some(final_url) = final_request.URL() else {
        return;
      };
      let request = to_http_request(final_request, body);
      on_main(move |mtm| serve_redirected(mtm, route, task, final_url, request, redirects_left));
    });
    let result = objc2::exception::catch(AssertUnwindSafe(|| unsafe {
      let _: () = msg_send![
        &*wk_task,
        _willPerformRedirection: &*ns_response,
        newRequest: &*ns_request,
        completionHandler: &*completion
      ];
    }));
    if result.is_err() {
      #[cfg(feature = "tracing")]
      tracing::error!("WebKit refused the redirect of a custom protocol task");
    }
  } else if responds_to(&wk_task, sel!(_didPerformRedirection:newRequest:)) {
    let result = objc2::exception::catch(AssertUnwindSafe(|| unsafe {
      let _: () = msg_send![
        &*wk_task,
        _didPerformRedirection: &*ns_response,
        newRequest: &*ns_request
      ];
    }));
    if result.is_err() {
      #[cfg(feature = "tracing")]
      tracing::error!("WebKit refused the redirect of a custom protocol task");
      return;
    }
    let request = to_http_request(&ns_request, body);
    serve_redirected(mtm, route, task, new_url, request, redirects_left);
  } else {
    respond(mtm, task, url, response)
  }
}

/// Serves the request that follows a redirect with the route's handler, if it still exists.
fn serve_redirected(
  mtm: MainThreadMarker,
  route: Route,
  task: Task,
  url: Retained<NSURL>,
  request: Option<Request<Vec<u8>>>,
  redirects_left: u8,
) {
  let Some(function) = route.function() else {
    #[cfg(feature = "tracing")]
    tracing::warn!("WebView dropped while following a custom protocol redirect");
    return;
  };
  match request {
    Some(request) => dispatch(route, function, task, url, request, redirects_left),
    None => respond(mtm, task, &url, not_found()),
  }
}

fn responds_to(task: &ProtocolObject<dyn WKURLSchemeTask>, sel: Sel) -> bool {
  let responds: Bool = unsafe { msg_send![task, respondsToSelector: sel] };
  responds.as_bool()
}

/// Method, headers and body of the request that follows a redirect with `status`, as in the
/// Fetch standard: `303` (except for `HEAD`), and `301`/`302` for `POST`, switch to a bodiless `GET`.
fn redirected_request(
  status: StatusCode,
  method: Method,
  mut headers: HeaderMap,
  body: Vec<u8>,
) -> (Method, HeaderMap, Vec<u8>) {
  let to_get = (status == StatusCode::SEE_OTHER && method != Method::HEAD)
    || (matches!(status, StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND)
      && method == Method::POST);
  if !to_get {
    return (method, headers, body);
  }
  for name in [
    CONTENT_TYPE,
    CONTENT_LENGTH,
    http::header::CONTENT_ENCODING,
    http::header::CONTENT_LANGUAGE,
  ] {
    headers.remove(name);
  }
  (Method::GET, headers, Vec::new())
}

fn read_body(request: &NSURLRequest) -> Vec<u8> {
  if let Some(body) = request.HTTPBody() {
    return body.to_vec();
  }
  let mut sent_form_body = Vec::new();
  if let Some(body_stream) = request.HTTPBodyStream() {
    body_stream.open();

    let mut buf = [0u8; 128];
    while body_stream.hasBytesAvailable() {
      let count =
        unsafe { body_stream.read_maxLength(NonNull::new(buf.as_mut_ptr()).unwrap(), buf.len()) };
      sent_form_body.extend_from_slice(&buf[..count as usize]);
    }

    body_stream.close();
  }
  sent_form_body
}

fn to_http_request(request: &NSURLRequest, body: Vec<u8>) -> Option<Request<Vec<u8>>> {
  let uri = request.URL()?.absoluteString()?.to_string();
  // Get request method (GET, POST, PUT etc...)
  let method = request
    .HTTPMethod()
    .map(|m| m.to_string())
    .unwrap_or_else(|| "GET".to_string());

  let mut http_request = Request::builder().uri(uri).method(method.as_str());

  // get all our headers values and inject them in our request
  if let Some(all_headers) = request.allHTTPHeaderFields() {
    for current_header in all_headers.allKeys().iter() {
      let header_value = all_headers.valueForKey(&current_header).unwrap();
      http_request = http_request.header(current_header.to_string(), header_value.to_string());
    }
  }

  http_request.body(body).ok()
}

fn not_found() -> HttpResponse<Cow<'static, [u8]>> {
  let mut not_found = HttpResponse::default();
  *not_found.status_mut() = StatusCode::NOT_FOUND;
  not_found
}

/// Sends custom protocol responses to WebKit, unless WebKit already stopped the request.
///
/// WebKit hands us each request as a task. It stops the task on the main thread when it no longer
/// wants the response (e.g. a page reload), and calling a stopped task throws an exception.
/// Responding on the main thread keeps WebKit from stopping a task mid-response.
mod task {
  use std::mem::ManuallyDrop;

  use super::*;

  type WKTask = ProtocolObject<dyn WKURLSchemeTask>;

  /// Memory addresses of the tasks we can still respond to.
  struct Live(RefCell<BTreeSet<usize>>);

  impl Live {
    fn addresses(mtm: MainThreadMarker) -> &'static Self {
      static LIVE: MainThreadBound<Live> = MainThreadBound::new(
        Live(RefCell::new(BTreeSet::new())),
        // SAFETY: a static's initializer runs at compile time, on no thread.
        unsafe { MainThreadMarker::new_unchecked() },
      );

      LIVE.get(mtm)
    }

    /// Returns `false` if the task already existed.
    fn insert(&self, task: &WKTask) -> bool {
      let inserted = self.0.borrow_mut().insert(ptr::from_ref(task).addr());
      debug_assert!(inserted, "WebKit started a task that is already live");
      inserted
    }

    /// Returns `true` if the task was live.
    fn remove(&self, task: &WKTask) -> bool {
      self.0.borrow_mut().remove(&ptr::from_ref(task).addr())
    }

    fn contains(&self, task: &WKTask) -> bool {
      self.0.borrow().contains(&ptr::from_ref(task).addr())
    }
  }

  /// A responder's task.
  ///
  /// [`Retained`] prevents the task's deallocation, so the allocator can't reuse its address.
  /// Responding or dropping consumes the `Task`, releasing the task on the main thread. `Task` is
  /// [`Send`], but its methods take a [`MainThreadMarker`] to force main thread execution.
  pub(super) struct Task(ManuallyDrop<MainThreadBound<Retained<WKTask>>>);

  impl Task {
    pub(super) fn start(mtm: MainThreadMarker, task: &WKTask) -> Self {
      Live::addresses(mtm).insert(task);
      Self(ManuallyDrop::new(MainThreadBound::new(task.retain(), mtm)))
    }

    pub(super) fn stop(mtm: MainThreadMarker, task: &WKTask) {
      Live::addresses(mtm).remove(task);
    }

    pub(super) fn respond(
      self,
      mtm: MainThreadMarker,
      response: &NSHTTPURLResponse,
      body: &NSData,
    ) {
      let Some(task) = self.take(mtm) else { return };

      // SAFETY: Called in WebKit's documented order. See `Self::take`.
      unsafe {
        task.didReceiveResponse(response);
        task.didReceiveData(body);
        task.didFinish();
      }
    }

    pub(super) fn error(self, mtm: MainThreadMarker) {
      let Some(task) = self.take(mtm) else { return };

      // SAFETY: No other webkit calls have been called for the task yet. See `Self::take`.
      unsafe {
        task.didFailWithError(&NSError::new(NSURLErrorBadServerResponse, NSURLErrorDomain))
      };
    }

    /// The task, while WebKit hasn't stopped it, for calls that keep it running (redirects).
    ///
    /// Don't hold onto the returned task past the current main thread turn: WebKit may stop it.
    pub(super) fn live(&self, mtm: MainThreadMarker) -> Option<&WKTask> {
      let task = self.0.get(mtm);
      Live::addresses(mtm).contains(task).then_some(&**task)
    }

    /// Takes out the tracked task, returning `None` if WebKit stopped it.
    ///
    /// Don't hold onto the returned task or its address. Calling the task after a response throws.
    /// Once the [`Retained`] drops, the allocator can reuse the address.
    fn take(self, mtm: MainThreadMarker) -> Option<Retained<WKTask>> {
      let task = self.0.get(mtm);
      Live::addresses(mtm).remove(task).then(|| task.retain())
    }
  }

  impl Drop for Task {
    fn drop(&mut self) {
      // SAFETY: The `ManuallyDrop` is never used again.
      let task = unsafe { ManuallyDrop::take(&mut self.0) };

      // `drop` can run on any thread. Remove the address and drop the `Retained` together on main,
      // where nothing can run between them.
      on_main(move |mtm| {
        let task: Retained<_> = task.into_inner(mtm);
        Live::addresses(mtm).remove(&task);
      });
    }
  }
}

/// Converts the status and headers of `sent_response` for WebKit, or `None` if Foundation rejects
/// them.
fn ns_response(
  url: &NSURL,
  sent_response: &HttpResponse<Cow<'_, [u8]>>,
) -> Option<Retained<NSHTTPURLResponse>> {
  let content_len = sent_response.body().len();
  let wanted_version = format!("{:#?}", sent_response.version());

  let headers = NSMutableDictionary::new();
  headers.insert(
    &*NSString::from_str(CONTENT_LENGTH.as_str()),
    &*NSString::from_str(&content_len.to_string()),
  );

  for (name, value) in sent_response.headers().iter() {
    if let Ok(value) = value.to_str() {
      headers.insert(
        &*NSString::from_str(name.as_str()),
        &*NSString::from_str(value),
      );
    }
  }

  let urlresponse = NSHTTPURLResponse::alloc();
  NSHTTPURLResponse::initWithURL_statusCode_HTTPVersion_headerFields(
    urlresponse,
    url,
    sent_response.status().as_u16() as isize,
    Some(&NSString::from_str(&wanted_version)),
    Some(&headers),
  )
}

/// Converts `sent_response` for WebKit, or `None` if Foundation rejects it.
fn webkit_response(
  url: &NSURL,
  sent_response: HttpResponse<Cow<'_, [u8]>>,
) -> Option<(Retained<NSHTTPURLResponse>, Retained<NSData>)> {
  let response = ns_response(url, &sent_response)?;

  let data = match sent_response.into_body() {
    Cow::Owned(content) => NSData::from_vec(content),
    Cow::Borrowed(content) => NSData::with_bytes(content),
  };

  Some((response, data))
}

/// Runs `f` on the main thread, queuing it when called from another thread.
fn on_main(f: impl FnOnce(MainThreadMarker) + Send + 'static) {
  match MainThreadMarker::new() {
    Some(mtm) => f(mtm),
    None => DispatchQueue::main().exec_async(move || {
      // SAFETY: the main queue runs on the main thread.
      f(unsafe { MainThreadMarker::new_unchecked() })
    }),
  }
}

extern "C" fn stop_task(
  _this: &ProtocolObject<dyn WKURLSchemeHandler>,
  _sel: objc2::runtime::Sel,
  webview: &WryWebView,
  task: &ProtocolObject<dyn WKURLSchemeTask>,
) {
  Task::stop(webview.mtm(), task);
}

extern "C" fn dealloc(this: &AnyObject, _sel: objc2::runtime::Sel) {
  unsafe {
    // Zero-initialized by `new`, so it may be null before `new_ns_view` sets it.
    let ivar = this.class().instance_variable(c"webview_id").unwrap();
    let webview_id: *mut c_char = *ivar.load(this);
    if !webview_id.is_null() {
      drop(CString::from_raw(webview_id));
    }

    let _: () = objc2::msg_send![super(this, NSObject::class()), dealloc];
  }
}
