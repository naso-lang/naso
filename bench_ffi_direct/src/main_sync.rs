// Sync benchmark using multi_threaded_accept (proven to work on gVisor)
use naso_ffi::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

fn main() {
    // Use the multi-threaded accept functions
    let addr = "0.0.0.0:8095";
    let bind_fd = naso_tcp_bind_multithreaded(addr.as_ptr(), addr.len(), 1);
    if bind_fd == 0 {
        eprintln!("Failed to bind to {}", addr);
        return;
    }
    let fd = bind_fd;
    println!("Server listening on {} (fd={})", addr, fd);

    let http_response = b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\n\r\nHello, World!";

    // Start multi-threaded accept with 4 workers (creates AcceptWorker threads)
    let listener_fds = [fd];
    let _ = naso_start_multithreaded_accept(listener_fds.as_ptr(), 1, 4);

    let running = Arc::new(AtomicBool::new(true));
    let mut handles = vec![];

    // Shared connection queue
    let conn_queue = Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));

    // Worker threads - 4 workers
    for worker_id in 0..4 {
        let running_worker = running.clone();
        let conn_queue_worker = conn_queue.clone();
        let handle = thread::spawn(move || {
            let mut read_buf = [0u8; 1024];
            println!("Worker {} started", worker_id);

            while running_worker.load(Ordering::Relaxed) {
                // Try to get a connection to process
                let client_fd = {
                    let mut queue = conn_queue_worker.lock().unwrap();
                    let fd = queue.pop();
                    eprintln!("Worker {}: popped from queue: {:?}, queue len: {}", worker_id, fd, queue.len());
                    fd
                };

                if let Some(client_fd) = client_fd {
                    eprintln!("Worker {}: processing client_fd={}", worker_id, client_fd);
                    // Read synchronously using sharded table
                    let bytes_read = naso_read_sharded(client_fd, read_buf.as_mut_ptr(), 1024);
                    eprintln!("Worker {}: read {} bytes", worker_id, bytes_read);

                    if bytes_read > 0 {
                        // Write synchronously using sharded table
                        let _ = naso_write_sharded(client_fd, http_response.as_ptr() as *mut u8, http_response.len());
                        eprintln!("Worker {}: wrote response", worker_id);
                    }

                    naso_close_sharded(client_fd);
                    eprintln!("Worker {}: closed client_fd={}", worker_id, client_fd);
                } else {
                    std::thread::sleep(std::time::Duration::from_micros(100));
                }
            }
            println!("Worker {} stopped", worker_id);
        });
        handles.push(handle);
    }

    // Accept threads - multiple threads doing accept loop directly (like AcceptWorker)
    for accept_id in 0..4 {
        let running_accept = running.clone();
        let conn_queue_accept = conn_queue.clone();
        let accept_handle = thread::spawn(move || {
            println!("Accept thread {} started", accept_id);
            let table = global_sharded_fd_table();
            let shard_index = table.get_shard_index(fd);
            let shard_mutex = table.get_shard(shard_index);
            let mut out = [0u64, 0u64];
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                while running_accept.load(Ordering::Relaxed) {
                    eprintln!("Accept thread {}: loop iteration", accept_id);
                    // Direct accept loop like AcceptWorker
                    let mut shard = shard_mutex.lock().unwrap();
                    eprintln!("Accept thread {}: got shard lock", accept_id);
                    let Some(listener) = shard.listeners.get(&fd) else {
                        eprintln!("Accept thread {}: Listener {} not found", accept_id, fd);
                        drop(shard);
                        std::thread::sleep(std::time::Duration::from_millis(1));
                        continue;
                    };
                    
                    match listener.try_clone() {
                        Ok(listener_clone) => {
                            eprintln!("Accept thread {}: cloned listener", accept_id);
                            drop(shard); // Release lock before accept
                            match listener_clone.accept() {
                                Ok((stream, _addr)) => {
                                    eprintln!("Accept thread {}: accept succeeded", accept_id);
                                    let _ = stream.set_nonblocking(false);
                                    let stream_fd = table.insert_stream(stream);
                                    
                                    unsafe {
                                        std::ptr::write(out.as_mut_ptr(), fd);
                                        std::ptr::write(out.as_mut_ptr().add(1), stream_fd);
                                    }
                                    
                                    eprintln!("Accept thread {}: accept success listener={}, stream={}", accept_id, fd, stream_fd);
                                    let mut queue = conn_queue_accept.lock().unwrap();
                                    queue.push(stream_fd);
                                    eprintln!("Accept thread {}: pushed client_fd={} to queue, queue len={}", accept_id, stream_fd, queue.len());
                                }
                                Err(e) => {
                                    eprintln!("Accept thread {}: accept error: {:?}", accept_id, e);
                                    // No connection pending, sleep briefly
                                    std::thread::sleep(std::time::Duration::from_millis(1));
                                }
                            }
                        }
                        Err(e) => {
                            eprintln!("Accept thread {}: clone error: {:?}", accept_id, e);
                            std::thread::sleep(std::time::Duration::from_millis(1));
                        }
                    }
                }
            }));
            if let Err(e) = result {
                eprintln!("Accept thread {} panicked: {:?}", accept_id, e);
            }
            println!("Accept thread {} stopped", accept_id);
        });
        handles.push(accept_handle);
    }

    // Handle shutdown gracefully
    ctrlc::set_handler(move || {
        println!("Shutting down...");
        running.store(false, Ordering::Relaxed);
        naso_stop_multithreaded_accept();
    }).expect("Error setting Ctrl-C handler");

    // Wait for all workers
    for handle in handles {
        handle.join().unwrap();
    }
}