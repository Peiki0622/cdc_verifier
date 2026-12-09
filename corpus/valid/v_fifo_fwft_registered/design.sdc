create_clock -name wclk -period 8.0  [get_ports wclk]
create_clock -name rclk -period 11.0 [get_ports rclk]
set_clock_groups -asynchronous -group {wclk} -group {rclk}
set_input_delay -clock wclk 1.0 [get_ports {winc wdata walt_in}]
set_input_delay -clock rclk 1.0 [get_ports {rpop local_en}]
