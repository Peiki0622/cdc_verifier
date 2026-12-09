create_clock -name clk_a -period 10.0 [get_ports clk_a]
set_input_delay -clock clk_a 1.0 [get_ports {d_in clr_in}]
