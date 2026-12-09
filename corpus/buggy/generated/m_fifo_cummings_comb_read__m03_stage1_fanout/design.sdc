create_clock -name wclk -period 10.0 [get_ports wclk]
create_clock -name rclk -period 13.0 [get_ports rclk]
set_clock_groups -asynchronous -group {wclk} -group {rclk}
set_input_delay -clock wclk 1.0 [get_ports {winc wdata walt_in}]
set_input_delay -clock rclk 1.0 [get_ports {rinc local_en}]
